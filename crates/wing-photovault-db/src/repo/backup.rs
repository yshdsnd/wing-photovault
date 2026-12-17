use super::*;

#[derive(Debug, Clone)]
pub struct SyncBackupCandidateRow {
    pub file_id: i64,
    pub asset_id: Option<i64>,
    pub content_id: i64,
    pub src_storage_id: String,
    pub src_tier: String,
    pub rel_path: String,
    pub file_name: String,
    pub file_stem: String,
    pub ext: String,
    pub byte_size: u64,
    pub mtime_ns: i64,
    pub ctime_ns: Option<i64>,
    pub media_kind: MediaKind,
    pub format: String,
    pub role: String,
    pub hash_algo: HashAlgorithm,
    pub hash_hex: String,
    pub partial_hash: Option<String>,
}

#[derive(Debug, Clone)]
pub struct VerifyCandidateRow {
    pub file_id: i64,
    pub asset_id: Option<i64>,
    pub content_id: i64,
    pub storage_id: String,
    pub rel_path: String,
    pub byte_size: u64,
    pub mtime_ns: i64,
    pub hash_algo: HashAlgorithm,
    pub expected_hash: String,
    pub last_verified_at: Option<String>,
}


#[derive(Debug, Clone)]
pub struct BackupCopyLocation {
    pub file_id: i64,
    pub storage_id: String,
    pub rel_path: String,
    pub byte_size: i64,
}


#[derive(Debug, Clone, Serialize)]
pub struct ConflictFileDetail {
    pub file_id: i64,
    pub asset_id: Option<i64>,
    pub content_id: Option<i64>,
    pub storage_id: String,
    pub rel_path: String,
    pub role: String,
    pub presence: String,
    pub byte_size: i64,
    pub mtime_ns: i64,
    pub hash_algo: Option<String>,
    pub hash_hex: Option<String>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub captured_at: Option<String>,
    pub camera_model: Option<String>,
}


#[cfg(any(test, feature = "legacy-benchmarks"))]
impl Database {
    /// Select present files whose `content_id` does not yet exist on the destination logical
    /// backup domain (`dst_domain`), deduplicated per `content_id` preferring `hot` > `warm` > `archive` > `inbox` > `backup`.
    /// Supports optional `src_storage_filter` and boundary-aware `src_path_prefix` (`storage:path`).
    /// When `skip_exported` is true, `role = 'exported'` derivative files are omitted **only** when
    /// their parent `asset_id` already has a present non-exported original backed up on `dst_domain` (Fail Closed).
    #[allow(clippy::too_many_arguments)]
    pub fn select_sync_backup_candidates(
        &self,
        dst_storage_id: &str,
        dst_domain: &str,
        src_storage_filter: Option<&str>,
        src_path_prefix: Option<&str>,
        include_sidecars: bool,
        skip_exported: bool,
        limit: Option<usize>,
    ) -> DbResult<Vec<SyncBackupCandidateRow>> {
        self.select_sync_backup_candidates_filtered(
            dst_storage_id,
            dst_domain,
            src_storage_filter,
            src_path_prefix,
            None,
            None,
            include_sidecars,
            skip_exported,
            limit,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn select_sync_backup_candidates_filtered(
        &self,
        dst_storage_id: &str,
        dst_domain: &str,
        src_storage_filter: Option<&str>,
        src_path_prefix: Option<&str>,
        path_contains: Option<&str>,
        path_regex: Option<&str>,
        include_sidecars: bool,
        skip_exported: bool,
        limit: Option<usize>,
    ) -> DbResult<Vec<SyncBackupCandidateRow>> {
        let compiled_rx = path_regex.map(compile_path_regex).transpose()?;
        let mut sql = String::from(
            "SELECT f.id, f.asset_id, f.content_id, f.storage_id, s.tier, f.rel_path,
                    f.file_name, f.file_stem, f.ext, f.byte_size, f.mtime_ns, f.ctime_ns,
                    c.media_kind, c.format, f.role, c.hash_algo, c.hash_hex, c.partial_hash
             FROM files f
             JOIN storages s ON s.id = f.storage_id
             JOIN contents c ON c.id = f.content_id
             WHERE f.presence = 'present'
               AND f.content_id IS NOT NULL
               AND f.role NOT IN ('quarantined', 'trashed', 'deleted')
               AND f.storage_id != ?
               AND NOT EXISTS (
                   SELECT 1
                   FROM files fb
                   JOIN storages sb ON sb.id = fb.storage_id
                   WHERE fb.content_id = f.content_id
                     AND fb.presence = 'present'
                     AND (fb.storage_id = ? OR (sb.tier = 'backup' AND COALESCE(NULLIF(TRIM(sb.backup_domain), ''), NULLIF(TRIM(sb.failure_domain), ''), sb.id) = ?))
               )",
        );
        let mut binds: Vec<rusqlite::types::Value> = vec![
            dst_storage_id.to_string().into(),
            dst_storage_id.to_string().into(),
            dst_domain.to_string().into(),
        ];
        if !include_sidecars {
            sql.push_str(" AND f.role != 'sidecar'");
        }
        if skip_exported {
            sql.push_str(
                " AND NOT (
                    f.role = 'exported'
                    AND f.asset_id IS NOT NULL
                    AND EXISTS (
                        SELECT 1
                        FROM files fo
                        JOIN storages so ON so.id = fo.storage_id
                        WHERE fo.asset_id = f.asset_id
                          AND fo.presence = 'present'
                          AND fo.role NOT IN ('exported', 'sidecar', 'quarantined', 'trashed', 'deleted')
                          AND (fo.storage_id = ? OR (so.tier = 'backup' AND COALESCE(NULLIF(TRIM(so.backup_domain), ''), NULLIF(TRIM(so.failure_domain), ''), so.id) = ?))
                    )
                )",
            );
            binds.push(dst_storage_id.to_string().into());
            binds.push(dst_domain.to_string().into());
        }
        if let Some(src) = src_storage_filter {
            sql.push_str(" AND f.storage_id = ?");
            binds.push(src.to_string().into());
        }
        append_target_path_and_contains_sql(
            &mut sql,
            &mut binds,
            "f.rel_path",
            src_path_prefix,
            path_contains,
        );
        sql.push_str(
            " ORDER BY s.priority DESC,
              CASE s.tier
                  WHEN 'hot' THEN 0
                  WHEN 'warm' THEN 1
                  WHEN 'archive' THEN 2
                  WHEN 'inbox' THEN 3
                  ELSE 4
              END ASC, f.id ASC",
        );

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(binds), |r| {
            let mk_str: String = r.get(12)?;
            let media_kind = match mk_str.as_str() {
                "image" => MediaKind::Image,
                "raw" => MediaKind::Raw,
                "video" => MediaKind::Video,
                _ => MediaKind::Other,
            };
            let algo_str: String = r.get(15)?;
            let hash_algo = match algo_str.as_str() {
                "sha256" => HashAlgorithm::Sha256,
                _ => HashAlgorithm::Blake3,
            };
            Ok(SyncBackupCandidateRow {
                file_id: r.get(0)?,
                asset_id: r.get(1)?,
                content_id: r.get(2)?,
                src_storage_id: r.get(3)?,
                src_tier: r.get(4)?,
                rel_path: r.get(5)?,
                file_name: r.get(6)?,
                file_stem: r.get(7)?,
                ext: r.get(8)?,
                byte_size: r.get::<_, i64>(9)?.max(0) as u64,
                mtime_ns: r.get(10)?,
                ctime_ns: r.get(11)?,
                media_kind,
                format: r.get(13)?,
                role: r.get(14)?,
                hash_algo,
                hash_hex: r.get(16)?,
                partial_hash: r.get(17)?,
            })
        })?;

        let mut seen_contents: HashSet<i64> = HashSet::new();
        let mut out = Vec::new();
        for row in rows {
            let item = row?;
            if let Some(ref rx) = compiled_rx {
                let norm = item.rel_path.replace('\\', "/");
                if !rx.is_match(&norm) {
                    continue;
                }
            }
            if seen_contents.insert(item.content_id) {
                out.push(item);
                if let Some(lim) = limit {
                    if lim > 0 && out.len() >= lim {
                        break;
                    }
                }
            }
        }
        Ok(out)
    }

    /// Select present files on a backup storage for disaster/accident restore (`wingpv backup --restore`),
    /// optionally scoped by boundary-aware `path_prefix` (`<backup_storage>:<path>`).
    pub fn select_backup_restore_candidates(
        &self,
        backup_storage_id: &str,
        path_prefix: Option<&str>,
        include_sidecars: bool,
        limit: Option<usize>,
    ) -> DbResult<Vec<SyncBackupCandidateRow>> {
        self.select_backup_restore_candidates_range(
            backup_storage_id,
            path_prefix,
            None,
            None,
            include_sidecars,
            limit,
        )
    }

    /// Select present files on a backup storage for non-destructive restore (`backup --restore`),
    /// optionally filtered by boundary-aware `path_prefix` and capture date bounds (`from_date` / `to_date`).
    #[allow(clippy::too_many_arguments)]
    pub fn select_backup_restore_candidates_range(
        &self,
        backup_storage_id: &str,
        path_prefix: Option<&str>,
        from_date: Option<&str>,
        to_date: Option<&str>,
        include_sidecars: bool,
        limit: Option<usize>,
    ) -> DbResult<Vec<SyncBackupCandidateRow>> {
        self.select_backup_restore_candidates_filtered(
            backup_storage_id,
            path_prefix,
            None,
            None,
            from_date,
            to_date,
            include_sidecars,
            limit,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn select_backup_restore_candidates_filtered(
        &self,
        backup_storage_id: &str,
        path_prefix: Option<&str>,
        path_contains: Option<&str>,
        path_regex: Option<&str>,
        from_date: Option<&str>,
        to_date: Option<&str>,
        include_sidecars: bool,
        limit: Option<usize>,
    ) -> DbResult<Vec<SyncBackupCandidateRow>> {
        let compiled_rx = path_regex.map(compile_path_regex).transpose()?;
        let mut sql = String::from(
            "SELECT f.id, f.asset_id, f.content_id, f.storage_id, s.tier, f.rel_path,
                    f.file_name, f.file_stem, f.ext, f.byte_size, f.mtime_ns, f.ctime_ns,
                    c.media_kind, c.format, f.role, c.hash_algo, c.hash_hex, c.partial_hash
             FROM files f
             JOIN storages s ON s.id = f.storage_id
             JOIN contents c ON c.id = f.content_id
             LEFT JOIN assets a ON a.id = f.asset_id
             WHERE f.storage_id = ?
               AND f.presence = 'present'
               AND f.content_id IS NOT NULL
               AND f.role NOT IN ('quarantined', 'trashed', 'deleted')",
        );
        let mut binds: Vec<rusqlite::types::Value> = vec![backup_storage_id.to_string().into()];
        if !include_sidecars {
            sql.push_str(" AND f.role != 'sidecar'");
        }
        append_target_path_and_contains_sql(
            &mut sql,
            &mut binds,
            "f.rel_path",
            path_prefix,
            path_contains,
        );
        if let Some(from) = from_date.map(str::trim).filter(|s| !s.is_empty()) {
            sql.push_str(" AND a.captured_at >= ?");
            binds.push(from.to_string().into());
        }
        if let Some(to) = to_date.map(str::trim).filter(|s| !s.is_empty()) {
            sql.push_str(" AND a.captured_at <= ?");
            binds.push(to.to_string().into());
        }
        sql.push_str(" ORDER BY f.rel_path ASC, f.id ASC");
        if compiled_rx.is_none() {
            if let Some(lim) = limit {
                if lim > 0 {
                    sql.push_str(" LIMIT ?");
                    binds.push((lim as i64).into());
                }
            }
        }

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(binds), |r| {
            let mk_str: String = r.get(12)?;
            let media_kind = match mk_str.as_str() {
                "image" => MediaKind::Image,
                "raw" => MediaKind::Raw,
                "video" => MediaKind::Video,
                _ => MediaKind::Other,
            };
            let algo_str: String = r.get(15)?;
            let hash_algo = match algo_str.as_str() {
                "sha256" => HashAlgorithm::Sha256,
                _ => HashAlgorithm::Blake3,
            };
            Ok(SyncBackupCandidateRow {
                file_id: r.get(0)?,
                asset_id: r.get(1)?,
                content_id: r.get(2)?,
                src_storage_id: r.get(3)?,
                src_tier: r.get(4)?,
                rel_path: r.get(5)?,
                file_name: r.get(6)?,
                file_stem: r.get(7)?,
                ext: r.get(8)?,
                byte_size: r.get::<_, i64>(9)?.max(0) as u64,
                mtime_ns: r.get(10)?,
                ctime_ns: r.get(11)?,
                media_kind,
                format: r.get(13)?,
                role: r.get(14)?,
                hash_algo,
                hash_hex: r.get(16)?,
                partial_hash: r.get(17)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            let item = row?;
            if let Some(ref rx) = compiled_rx {
                let norm = item.rel_path.replace('\\', "/");
                if !rx.is_match(&norm) {
                    continue;
                }
            }
            out.push(item);
            if let Some(lim) = limit {
                if lim > 0 && out.len() >= lim {
                    break;
                }
            }
        }
        Ok(out)
    }

    /// Atomically register a file restored from backup onto `dst_storage_id`, preserving its
    /// `asset_id` and `content_id`, and commit its `operation_journal` row.
    pub fn register_restored_backup_file(
        &mut self,
        dst_storage_id: &str,
        src: &SyncBackupCandidateRow,
        restored_mtime_ns: i64,
        journal_id: Option<i64>,
    ) -> DbResult<i64> {
        let now = Utc::now().to_rfc3339();
        let restored_role = if src.role == "backup" {
            "original"
        } else {
            src.role.as_str()
        };
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO files (
                storage_id, rel_path, file_name, file_stem, ext, byte_size, mtime_ns, ctime_ns,
                content_id, asset_id, role, presence, last_seen_at, last_verified_at,
                created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'present', ?12, ?12, ?12, ?12)
             ON CONFLICT(storage_id, rel_path) DO UPDATE SET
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
            "SELECT id FROM files WHERE storage_id = ?1 AND rel_path = ?2",
            params![dst_storage_id, src.rel_path],
            |r| r.get(0),
        )?;
        if let Some(jid) = journal_id {
            tx.execute(
                "UPDATE operation_journal SET state = 'committed', updated_at = ?1 WHERE id = ?2",
                params![now, jid],
            )?;
        }
        bump_catalog_generation_conn(&tx)?;
        tx.commit()?;
        Ok(file_id)
    }

    /// Select present files with recorded hashes on a storage for integrity verification,
    /// prioritized by never-verified first, then oldest `last_verified_at`.
    pub fn select_verify_candidates(
        &self,
        storage_id: &str,
        older_than_iso: Option<&str>,
        limit: Option<usize>,
    ) -> DbResult<Vec<VerifyCandidateRow>> {
        self.select_verify_candidates_with_path(storage_id, None, older_than_iso, limit)
    }

    /// Select present files with recorded hashes on a storage (optionally scoped to a single
    /// file or folder prefix via boundary-aware matching) for integrity verification.
    pub fn select_verify_candidates_with_path(
        &self,
        storage_id: &str,
        path_prefix: Option<&str>,
        older_than_iso: Option<&str>,
        limit: Option<usize>,
    ) -> DbResult<Vec<VerifyCandidateRow>> {
        let mut sql = String::from(
            "SELECT f.id, f.asset_id, f.content_id, f.storage_id, f.rel_path,
                    f.byte_size, f.mtime_ns, c.hash_algo, c.hash_hex, f.last_verified_at
             FROM files f
             JOIN contents c ON c.id = f.content_id
             WHERE f.storage_id = ?
               AND f.presence = 'present'
               AND f.content_id IS NOT NULL",
        );
        let mut binds: Vec<rusqlite::types::Value> = vec![storage_id.to_string().into()];
        if let Some(raw_prefix) = path_prefix {
            let norm = raw_prefix.replace('\\', "/");
            let trimmed = norm.trim_matches('/');
            if !trimmed.is_empty() {
                let like_dir = escape_like_prefix_dir(trimmed);
                sql.push_str(
                    " AND (LOWER(f.rel_path) = LOWER(?) OR LOWER(f.rel_path) LIKE LOWER(?) ESCAPE '\\')",
                );
                binds.push(trimmed.to_string().into());
                binds.push(like_dir.into());
            }
        }
        if let Some(cutoff) = older_than_iso {
            sql.push_str(" AND (f.last_verified_at IS NULL OR f.last_verified_at < ?)");
            binds.push(cutoff.to_string().into());
        }
        sql.push_str(
            " ORDER BY CASE WHEN f.last_verified_at IS NULL THEN 0 ELSE 1 END,
                       f.last_verified_at ASC, f.id ASC",
        );
        if let Some(lim) = limit {
            if lim > 0 {
                sql.push_str(" LIMIT ?");
                binds.push((lim as i64).into());
            }
        }

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(binds), |r| {
            let algo_str: String = r.get(7)?;
            let hash_algo = match algo_str.as_str() {
                "sha256" => HashAlgorithm::Sha256,
                _ => HashAlgorithm::Blake3,
            };
            Ok(VerifyCandidateRow {
                file_id: r.get(0)?,
                asset_id: r.get(1)?,
                content_id: r.get(2)?,
                storage_id: r.get(3)?,
                rel_path: r.get(4)?,
                byte_size: r.get::<_, i64>(5)?.max(0) as u64,
                mtime_ns: r.get(6)?,
                hash_algo,
                expected_hash: r.get(8)?,
                last_verified_at: r.get(9)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }


    /// Batch-update `last_verified_at` and `last_seen_at` for verified-healthy files.
    pub fn record_verify_ok_batch(&mut self, file_ids: &[i64]) -> DbResult<u64> {
        if file_ids.is_empty() {
            return Ok(0);
        }
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;
        let mut updated = 0u64;
        {
            let mut stmt = tx.prepare_cached(
                "UPDATE files
                 SET last_verified_at = ?1, last_seen_at = ?1, updated_at = ?1
                 WHERE id = ?2",
            )?;
            for &fid in file_ids {
                updated += stmt.execute(params![now, fid])? as u64;
            }
        }
        tx.commit()?;
        Ok(updated)
    }


    /// List all present same-path content conflicts across all distinct `(src_storage, dst_storage)`
    /// pairs where `src_storage` is in `managed_src_ids` and `dst_storage` is a different storage.
    pub fn list_all_managed_conflicts(
        &self,
        managed_src_ids: &[&str],
        path_prefix: Option<&str>,
    ) -> DbResult<Vec<(ConflictFileDetail, ConflictFileDetail)>> {
        if managed_src_ids.is_empty() {
            return Ok(Vec::new());
        }
        let managed_set: HashSet<&str> = managed_src_ids.iter().copied().collect();
        let norm_prefix = path_prefix
            .map(|p| p.replace('\\', "/").trim_end_matches('*').to_ascii_lowercase())
            .filter(|p| !p.is_empty());

        let mut stmt = self.conn.prepare(
            "WITH conflict_paths AS (
                 SELECT rel_path
                 FROM files
                 WHERE presence = 'present'
                   AND content_id IS NOT NULL
                 GROUP BY rel_path
                 HAVING MIN(content_id) != MAX(content_id)
             )
             SELECT
                s.id, s.asset_id, s.content_id, s.storage_id, s.rel_path,
                s.role, s.presence, s.byte_size, s.mtime_ns,
                sc.hash_algo, sc.hash_hex, sa.width, sa.height, sa.captured_at, sa.camera_model,
                d.id, d.asset_id, d.content_id, d.storage_id, d.rel_path,
                d.role, d.presence, d.byte_size, d.mtime_ns,
                dc.hash_algo, dc.hash_hex, da.width, da.height, da.captured_at, da.camera_model
             FROM conflict_paths cp
             JOIN files s
               ON s.rel_path = cp.rel_path
              AND s.presence = 'present'
              AND s.content_id IS NOT NULL
             JOIN files d
               ON d.rel_path = cp.rel_path
              AND d.storage_id != s.storage_id
              AND d.presence = 'present'
              AND d.content_id IS NOT NULL
              AND d.content_id != s.content_id
             LEFT JOIN contents sc ON sc.id = s.content_id
             LEFT JOIN assets sa ON sa.id = s.asset_id
             LEFT JOIN contents dc ON dc.id = d.content_id
             LEFT JOIN assets da ON da.id = d.asset_id
             ORDER BY s.storage_id ASC, d.storage_id ASC, s.rel_path ASC",
        )?;

        let rows = stmt.query_map([], |r| {
            let src = ConflictFileDetail {
                file_id: r.get(0)?,
                asset_id: r.get(1)?,
                content_id: r.get(2)?,
                storage_id: r.get(3)?,
                rel_path: r.get(4)?,
                role: r.get(5)?,
                presence: r.get(6)?,
                byte_size: r.get(7)?,
                mtime_ns: r.get(8)?,
                hash_algo: r.get(9)?,
                hash_hex: r.get(10)?,
                width: r.get(11)?,
                height: r.get(12)?,
                captured_at: r.get(13)?,
                camera_model: r.get(14)?,
            };
            let dst = ConflictFileDetail {
                file_id: r.get(15)?,
                asset_id: r.get(16)?,
                content_id: r.get(17)?,
                storage_id: r.get(18)?,
                rel_path: r.get(19)?,
                role: r.get(20)?,
                presence: r.get(21)?,
                byte_size: r.get(22)?,
                mtime_ns: r.get(23)?,
                hash_algo: r.get(24)?,
                hash_hex: r.get(25)?,
                width: r.get(26)?,
                height: r.get(27)?,
                captured_at: r.get(28)?,
                camera_model: r.get(29)?,
            };
            Ok((src, dst))
        })?;

        let mut out = Vec::new();
        for row in rows {
            let (src, dst) = row?;
            if !managed_set.contains(src.storage_id.as_str()) {
                continue;
            }
            if let Some(ref pfx) = norm_prefix {
                if !src.rel_path.to_ascii_lowercase().starts_with(pfx.as_str()) {
                    continue;
                }
            }
            out.push((src, dst));
        }
        Ok(out)
    }

    /// List all present same-path content conflicts between `src_storage_id` and `dst_storage_id`
    /// (where both storages have a present file at the exact same `rel_path` with differing `content_id`).
    /// Optional `path_prefix` filters `rel_path` case-insensitively (`\` normalized to `/`).
    pub fn list_same_path_conflicts(
        &self,
        src_storage_id: &str,
        dst_storage_id: &str,
        path_prefix: Option<&str>,
    ) -> DbResult<Vec<(ConflictFileDetail, ConflictFileDetail)>> {
        let norm_prefix = path_prefix
            .map(|p| p.replace('\\', "/").trim_end_matches('*').to_ascii_lowercase())
            .filter(|p| !p.is_empty());

        let mut stmt = self.conn.prepare(
            "WITH conflict_paths AS (
                 SELECT rel_path
                 FROM files
                 WHERE presence = 'present'
                   AND content_id IS NOT NULL
                   AND storage_id IN (?1, ?2)
                 GROUP BY rel_path
                 HAVING MIN(content_id) != MAX(content_id)
             )
             SELECT
                s.id, s.asset_id, s.content_id, s.storage_id, s.rel_path,
                s.role, s.presence, s.byte_size, s.mtime_ns,
                sc.hash_algo, sc.hash_hex, sa.width, sa.height, sa.captured_at, sa.camera_model,
                d.id, d.asset_id, d.content_id, d.storage_id, d.rel_path,
                d.role, d.presence, d.byte_size, d.mtime_ns,
                dc.hash_algo, dc.hash_hex, da.width, da.height, da.captured_at, da.camera_model
             FROM conflict_paths cp
             JOIN files s
               ON s.storage_id = ?1
              AND s.rel_path = cp.rel_path
              AND s.presence = 'present'
             JOIN files d
               ON d.storage_id = ?2
              AND d.rel_path = cp.rel_path
              AND d.presence = 'present'
             LEFT JOIN contents sc ON sc.id = s.content_id
             LEFT JOIN assets sa ON sa.id = s.asset_id
             LEFT JOIN contents dc ON dc.id = d.content_id
             LEFT JOIN assets da ON da.id = d.asset_id
             WHERE s.content_id IS NOT NULL
               AND d.content_id IS NOT NULL
               AND s.content_id != d.content_id
             ORDER BY s.rel_path ASC",
        )?;

        let rows = stmt.query_map(params![src_storage_id, dst_storage_id], |r| {
            let src = ConflictFileDetail {
                file_id: r.get(0)?,
                asset_id: r.get(1)?,
                content_id: r.get(2)?,
                storage_id: r.get(3)?,
                rel_path: r.get(4)?,
                role: r.get(5)?,
                presence: r.get(6)?,
                byte_size: r.get(7)?,
                mtime_ns: r.get(8)?,
                hash_algo: r.get(9)?,
                hash_hex: r.get(10)?,
                width: r.get(11)?,
                height: r.get(12)?,
                captured_at: r.get(13)?,
                camera_model: r.get(14)?,
            };
            let dst = ConflictFileDetail {
                file_id: r.get(15)?,
                asset_id: r.get(16)?,
                content_id: r.get(17)?,
                storage_id: r.get(18)?,
                rel_path: r.get(19)?,
                role: r.get(20)?,
                presence: r.get(21)?,
                byte_size: r.get(22)?,
                mtime_ns: r.get(23)?,
                hash_algo: r.get(24)?,
                hash_hex: r.get(25)?,
                width: r.get(26)?,
                height: r.get(27)?,
                captured_at: r.get(28)?,
                camera_model: r.get(29)?,
            };
            Ok((src, dst))
        })?;

        let mut out = Vec::new();
        for row in rows {
            let (src, dst) = row?;
            if let Some(ref pfx) = norm_prefix {
                if !src.rel_path.to_ascii_lowercase().starts_with(pfx.as_str()) {
                    continue;
                }
            }
            out.push((src, dst));
        }
        Ok(out)
    }

    /// Fetch detailed metadata for a single cataloged file at `(storage_id, rel_path)`
    /// for conflict inspection and resolution.
    pub fn get_file_conflict_detail(
        &self,
        storage_id: &str,
        rel_path: &str,
    ) -> DbResult<Option<ConflictFileDetail>> {
        self.conn
            .query_row(
                "SELECT f.id, f.asset_id, f.content_id, f.storage_id, f.rel_path,
                        f.role, f.presence, f.byte_size, f.mtime_ns,
                        c.hash_algo, c.hash_hex,
                        a.width, a.height, a.captured_at, a.camera_model
                 FROM files f
                 LEFT JOIN contents c ON c.id = f.content_id
                 LEFT JOIN assets a ON a.id = f.asset_id
                 WHERE f.storage_id = ?1 AND f.rel_path = ?2",
                params![storage_id, rel_path],
                |r| {
                    Ok(ConflictFileDetail {
                        file_id: r.get(0)?,
                        asset_id: r.get(1)?,
                        content_id: r.get(2)?,
                        storage_id: r.get(3)?,
                        rel_path: r.get(4)?,
                        role: r.get(5)?,
                        presence: r.get(6)?,
                        byte_size: r.get(7)?,
                        mtime_ns: r.get(8)?,
                        hash_algo: r.get(9)?,
                        hash_hex: r.get(10)?,
                        width: r.get(11)?,
                        height: r.get(12)?,
                        captured_at: r.get(13)?,
                        camera_model: r.get(14)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    /// Atomically record a conflict resolution where `src_file_id` was safely quarantined and
    /// replaced on disk with a verified copy of the backup's original content.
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
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO quarantine_records (
                file_id, asset_id, content_id, orig_storage_id, orig_rel_path, orig_role,
                quarantine_path, hash_algo, hash_hex, byte_size, reason, status, quarantined_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'quarantined', ?12)",
            params![
                quarantine_input.file_id,
                quarantine_input.asset_id,
                quarantine_input.content_id,
                quarantine_input.orig_storage_id,
                quarantine_input.orig_rel_path,
                quarantine_input.orig_role,
                quarantine_input.quarantine_path,
                quarantine_input.hash_algo,
                quarantine_input.hash_hex,
                quarantine_input.byte_size,
                quarantine_input.reason,
                now,
            ],
        )?;
        let qrec_id = tx.last_insert_rowid();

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

        tx.execute(
            "UPDATE operation_journal
             SET state = 'committed', actual_hash = ?1, updated_at = ?2
             WHERE id = ?3",
            params![actual_hash, now, journal_id],
        )?;

        let resolve_note = format!(
            "resolved via resolve-conflict --mode use-backup (quarantine #{qrec_id})"
        );
        if let Some(fid) = failed_journal_id {
            tx.execute(
                "UPDATE operation_journal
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
            "UPDATE operation_journal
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

        bump_catalog_generation_conn(&tx)?;
        tx.commit()?;
        Ok(qrec_id)
    }

    /// Atomically update `files.rel_path` / `file_name` / `file_stem` after safely renaming a
    /// conflicting source file in place (preserving `file_id`, `asset_id`, and `content_id`).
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
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;

        let collision: Option<i64> = tx
            .query_row(
                "SELECT id FROM files WHERE storage_id = ?1 AND rel_path = ?2 AND id != ?3",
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

        tx.execute(
            "UPDATE operation_journal
             SET state = 'committed', updated_at = ?1
             WHERE id = ?2",
            params![now, journal_id],
        )?;

        let resolve_note = format!(
            "resolved via resolve-conflict --mode rename-src (renamed to {new_rel_path})"
        );
        if let Some(fid) = failed_journal_id {
            tx.execute(
                "UPDATE operation_journal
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
            "UPDATE operation_journal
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

        bump_catalog_generation_conn(&tx)?;
        tx.commit()?;
        Ok(())
    }


    /// List all present backup-tier file copies for a given `content_id`.
    /// Used by Fail-Closed archive eviction to physically verify at least one live,
    /// volume-matched, hash-identical backup copy before removing a local archive copy.
    pub fn list_backup_copies_for_content(
        &self,
        content_id: i64,
    ) -> DbResult<Vec<BackupCopyLocation>> {
        let mut stmt = self.conn.prepare(
            "SELECT f.id, f.storage_id, f.rel_path, f.byte_size
             FROM files f
             JOIN storages s ON s.id = f.storage_id
             WHERE f.content_id = ?1
               AND f.presence = 'present'
               AND f.role NOT IN ('quarantined', 'trashed', 'deleted')
               AND s.tier = 'backup'
             ORDER BY f.storage_id ASC, f.id ASC",
        )?;
        let rows = stmt.query_map(params![content_id], |r| {
            Ok(BackupCopyLocation {
                file_id: r.get(0)?,
                storage_id: r.get(1)?,
                rel_path: r.get(2)?,
                byte_size: r.get(3)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use wing_photovault_core::model::{AccessMode, BackupMode, MediaType, StorageTier};

    #[test]
    fn multi_domain_backup_stats_and_sync_candidates_work() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("pc", "Main PC", "windows").unwrap();
        let hot = StorageConfig {
            id: "ssd_hot".into(),
            root: PathBuf::from(r"G:\Photos"),
            media: MediaType::Nvme,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("pc-nvme".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        let eagle = StorageConfig {
            id: "nas_backup_eagle".into(),
            root: PathBuf::from(r"\\eagle\photos"),
            media: MediaType::Nas,
            tier: StorageTier::Backup,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::Managed,
            failure_domain: Some("nas-eagle".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        let saturn = StorageConfig {
            id: "nas_backup_saturn".into(),
            root: PathBuf::from(r"\\saturn\Photo"),
            media: MediaType::Nas,
            tier: StorageTier::Backup,
            access_mode: AccessMode::ReadOnly,
            backup_mode: BackupMode::External,
            failure_domain: Some("nas-saturn".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&hot, "pc", StorageStatus::Online).unwrap();
        db.upsert_storage(&eagle, "pc", StorageStatus::Online).unwrap();
        db.upsert_storage(&saturn, "pc", StorageStatus::Online).unwrap();
        let r_h = db.start_scan_run("ssd_hot", "full").unwrap();
        let r_e = db.start_scan_run("nas_backup_eagle", "full").unwrap();
        let r_s = db.start_scan_run("nas_backup_saturn", "full").unwrap();

        let mk = |sid: &str, rel: &str, hash: &str, role: FileRole| UpsertFileInput {
            storage_id: sid.into(),
            rel_path: rel.into(),
            file_name: rel.rsplit('/').next().unwrap().into(),
            file_stem: "IMG".into(),
            ext: ".jpg".into(),
            byte_size: 500,
            mtime_ns: 1,
            ctime_ns: None,
            media_kind: MediaKind::Image,
            format: "jpeg".into(),
            role,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: None,
        };

        // c1: hot + eagle + saturn (2 backup domains!)
        // c2: hot + eagle (1 backup domain)
        // c3: hot only (0 backup domains -> sync candidate for eagle!)
        db.upsert_scanned_batch(
            &[
                mk("ssd_hot", "2026/A.JPG", "h1", FileRole::Original),
                mk("ssd_hot", "2026/B.JPG", "h2", FileRole::Original),
                mk("ssd_hot", "2026/C.JPG", "h3", FileRole::Original),
            ],
            r_h,
        )
        .unwrap();
        db.upsert_scanned_batch(
            &[
                mk("nas_backup_eagle", "2026/A.JPG", "h1", FileRole::Backup),
                mk("nas_backup_eagle", "2026/B.JPG", "h2", FileRole::Backup),
            ],
            r_e,
        )
        .unwrap();
        db.upsert_scanned_batch(
            &[mk("nas_backup_saturn", "2026/A.JPG", "h1", FileRole::Backup)],
            r_s,
        )
        .unwrap();

        let st = db.stats().unwrap();
        assert_eq!(st.total_contents, 3);
        assert_eq!(st.backed_up_contents, 2);
        assert_eq!(st.backed_up_2plus_domains, 1);
        assert_eq!(st.by_backup_domain.len(), 2);
        assert!(st.by_backup_domain.iter().any(|b| b.label == "nas-eagle" && b.count == 2));
        assert!(st.by_backup_domain.iter().any(|b| b.label == "nas-saturn" && b.count == 1));

        // Sync candidates for eagle: only C.JPG!
        let cands = db
            .select_sync_backup_candidates(
                "nas_backup_eagle",
                "nas-eagle",
                None,
                None,
                false,
                false,
                None,
            )
            .unwrap();
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].rel_path, "2026/C.JPG");
    }

    #[test]
    fn sync_backup_skip_exported_only_skips_when_parent_original_backed_up() {
        use wing_photovault_core::model::{AccessMode, BackupMode, MediaType, StorageTier};

        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("h1", "host1", "windows").unwrap();
        let hot = StorageConfig {
            id: "ssd_hot".into(),
            root: PathBuf::from("/hot"),
            media: MediaType::Nvme,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("pc".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: Some(100),
            io_workers: None,
            exclude_paths: vec![],
        };
        let bak = StorageConfig {
            id: "nas_bak".into(),
            root: PathBuf::from("/bak"),
            media: MediaType::Nas,
            tier: StorageTier::Backup,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::Managed,
            failure_domain: Some("nas".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: Some(20),
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&hot, "h1", StorageStatus::Online).unwrap();
        db.upsert_storage(&bak, "h1", StorageStatus::Online).unwrap();

        let r_hot = db.start_scan_run("ssd_hot", "full").unwrap();
        let r_bak = db.start_scan_run("nas_bak", "full").unwrap();

        // Asset 1: RAW backed up on nas_bak + retouched exported JPEG on ssd_hot
        // Asset 2: RAW NOT backed up yet + retouched exported JPEG on ssd_hot
        let mk_meta = |ts: &str| {
            Some(ExtractedMetadata {
                extractor: "native".into(),
                captured_at: Some(ts.into()),
                camera_model: Some("Canon EOS R5".into()),
                ..Default::default()
            })
        };
        db.upsert_scanned_batch(
            &[
                UpsertFileInput {
                    storage_id: "ssd_hot".into(),
                    rel_path: "2026/IMG_0001.CR3".into(),
                    file_name: "IMG_0001.CR3".into(),
                    file_stem: "IMG_0001".into(),
                    ext: "cr3".into(),
                    byte_size: 40_000_000,
                    mtime_ns: 1,
                    ctime_ns: None,
                    media_kind: MediaKind::Raw,
                    format: "cr3".into(),
                    role: FileRole::Original,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: "raw1".into(),
                    partial_hash: None,
                    metadata: mk_meta("2026-10-01T10:00:00"),
                },
                UpsertFileInput {
                    storage_id: "ssd_hot".into(),
                    rel_path: "2026/Export/IMG_0001.JPG".into(),
                    file_name: "IMG_0001.JPG".into(),
                    file_stem: "IMG_0001".into(),
                    ext: "jpg".into(),
                    byte_size: 3_000_000,
                    mtime_ns: 2,
                    ctime_ns: None,
                    media_kind: MediaKind::Image,
                    format: "jpeg".into(),
                    role: FileRole::Original,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: "exp1".into(),
                    partial_hash: None,
                    metadata: mk_meta("2026-10-01T10:00:00"),
                },
                UpsertFileInput {
                    storage_id: "ssd_hot".into(),
                    rel_path: "2026/IMG_0002.CR3".into(),
                    file_name: "IMG_0002.CR3".into(),
                    file_stem: "IMG_0002".into(),
                    ext: "cr3".into(),
                    byte_size: 41_000_000,
                    mtime_ns: 3,
                    ctime_ns: None,
                    media_kind: MediaKind::Raw,
                    format: "cr3".into(),
                    role: FileRole::Original,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: "raw2".into(),
                    partial_hash: None,
                    metadata: mk_meta("2026-10-01T10:05:00"),
                },
                UpsertFileInput {
                    storage_id: "ssd_hot".into(),
                    rel_path: "2026/Export/IMG_0002.JPG".into(),
                    file_name: "IMG_0002.JPG".into(),
                    file_stem: "IMG_0002".into(),
                    ext: "jpg".into(),
                    byte_size: 3_100_000,
                    mtime_ns: 4,
                    ctime_ns: None,
                    media_kind: MediaKind::Image,
                    format: "jpeg".into(),
                    role: FileRole::Original,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: "exp2".into(),
                    partial_hash: None,
                    metadata: mk_meta("2026-10-01T10:05:00"),
                },
            ],
            r_hot,
        )
        .unwrap();

        // Back up ONLY raw1 onto nas_bak
        db.upsert_scanned_batch(
            &[UpsertFileInput {
                storage_id: "nas_bak".into(),
                rel_path: "2026/IMG_0001.CR3".into(),
                file_name: "IMG_0001.CR3".into(),
                file_stem: "IMG_0001".into(),
                ext: "cr3".into(),
                byte_size: 40_000_000,
                mtime_ns: 1,
                ctime_ns: None,
                media_kind: MediaKind::Raw,
                format: "cr3".into(),
                role: FileRole::Backup,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: "raw1".into(),
                partial_hash: None,
                metadata: mk_meta("2026-10-01T10:00:00"),
            }],
            r_bak,
        )
        .unwrap();

        // Link both exported JPEGs to their parent RAW assets (sets role = 'exported')
        let linked = db
            .link_derivative_jpegs(&DerivativeLinkOptions {
                dry_run: false,
                storage_id: Some("ssd_hot".into()),
                path_contains: Some("Export".into()),
                include_jpeg_to_jpeg: false,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(linked.linked_assets, 2);

        // Without skip_exported: exp1, raw2, exp2 are all candidates (3 items)
        let all_cands = db
            .select_sync_backup_candidates("nas_bak", "nas", None, None, false, false, None)
            .unwrap();
        assert_eq!(all_cands.len(), 3);

        // With skip_exported: exp1 is skipped (parent raw1 is backed up on nas),
        // while raw2 AND exp2 remain candidates (parent raw2 is NOT backed up yet — Fail Closed!)
        let filtered = db
            .select_sync_backup_candidates("nas_bak", "nas", None, None, false, true, None)
            .unwrap();
        let hashes: Vec<&str> = filtered.iter().map(|c| c.hash_hex.as_str()).collect();
        assert_eq!(hashes.len(), 2);
        assert!(hashes.contains(&"raw2"));
        assert!(hashes.contains(&"exp2"));
        assert!(!hashes.contains(&"exp1"));
    }

    #[test]
    fn conflict_queries_use_covering_index_and_detect_same_path_mismatches() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("h1", "host1", "windows").unwrap();
        let s_hot = StorageConfig {
            id: "ssd_hot".into(),
            root: PathBuf::from("C:/photos"),
            media: MediaType::Nvme,
            tier: StorageTier::Hot,
            priority: Some(100),
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("pc".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        let s_bak1 = StorageConfig {
            id: "nas_bak1".into(),
            root: PathBuf::from("Z:/bak1"),
            media: MediaType::Nas,
            tier: StorageTier::Backup,
            priority: Some(10),
            access_mode: AccessMode::ReadOnly,
            backup_mode: BackupMode::External,
            failure_domain: Some("nas1".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        let s_bak2 = StorageConfig {
            id: "nas_bak2".into(),
            root: PathBuf::from("Y:/bak2"),
            media: MediaType::Nas,
            tier: StorageTier::Backup,
            priority: Some(10),
            access_mode: AccessMode::ReadOnly,
            backup_mode: BackupMode::External,
            failure_domain: Some("nas2".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&s_hot, "h1", StorageStatus::Online).unwrap();
        db.upsert_storage(&s_bak1, "h1", StorageStatus::Online).unwrap();
        db.upsert_storage(&s_bak2, "h1", StorageStatus::Online).unwrap();

        let mk_file = |storage_id: &str, rel_path: &str, hash: &str, size: u64| UpsertFileInput {
            storage_id: storage_id.into(),
            rel_path: rel_path.into(),
            file_name: rel_path.rsplit('/').next().unwrap_or(rel_path).into(),
            file_stem: "IMG_0001".into(),
            ext: "jpg".into(),
            byte_size: size,
            mtime_ns: 1_000,
            ctime_ns: None,
            media_kind: MediaKind::Image,
            format: "jpeg".into(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: None,
        };

        // 1. Conflicting same-path file between ssd_hot and nas_bak1
        // 2. Identical same-path file between ssd_hot and nas_bak1 (NOT a conflict)
        // 3. Backup-only conflict between nas_bak1 and nas_bak2 (excluded when managed_src_ids = ["ssd_hot"])
        let run1 = db.start_scan_run("ssd_hot", "full").unwrap();
        db.upsert_scanned_batch(
            &[
                mk_file("ssd_hot", "2026/A/IMG_0001.JPG", "hash_hot_v1", 1000),
                mk_file("ssd_hot", "2026/B/IMG_0002.JPG", "hash_same", 2000),
            ],
            run1,
        )
        .unwrap();
        let run2 = db.start_scan_run("nas_bak1", "full").unwrap();
        db.upsert_scanned_batch(
            &[
                mk_file("nas_bak1", "2026/A/IMG_0001.JPG", "hash_bak_v2", 5000),
                mk_file("nas_bak1", "2026/B/IMG_0002.JPG", "hash_same", 2000),
                mk_file("nas_bak1", "2025/C/IMG_0003.JPG", "hash_bak1_only", 3000),
            ],
            run2,
        )
        .unwrap();
        let run3 = db.start_scan_run("nas_bak2", "full").unwrap();
        db.upsert_scanned_batch(
            &[mk_file("nas_bak2", "2025/C/IMG_0003.JPG", "hash_bak2_only", 3500)],
            run3,
        )
        .unwrap();

        // Verify list_all_managed_conflicts
        let all = db
            .list_all_managed_conflicts(&["ssd_hot"], None)
            .unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].0.storage_id, "ssd_hot");
        assert_eq!(all[0].1.storage_id, "nas_bak1");
        assert_eq!(all[0].0.rel_path, "2026/A/IMG_0001.JPG");

        // Case-insensitive path_prefix filter
        let pfx_hit = db
            .list_all_managed_conflicts(&["ssd_hot"], Some("2026/a/"))
            .unwrap();
        assert_eq!(pfx_hit.len(), 1);
        let pfx_miss = db
            .list_all_managed_conflicts(&["ssd_hot"], Some("2026/b/"))
            .unwrap();
        assert_eq!(pfx_miss.len(), 0);

        // Verify list_same_path_conflicts
        let same = db
            .list_same_path_conflicts("ssd_hot", "nas_bak1", None)
            .unwrap();
        assert_eq!(same.len(), 1);
        assert_eq!(same[0].0.byte_size, 1000);
        assert_eq!(same[0].1.byte_size, 5000);

        // Verify EXPLAIN QUERY PLAN uses the v8 covering index without temp B-tree for GROUP BY
        let mut plan_stmt = db
            .conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 WITH conflict_paths AS (
                     SELECT rel_path
                     FROM files
                     WHERE presence = 'present'
                       AND content_id IS NOT NULL
                     GROUP BY rel_path
                     HAVING MIN(content_id) != MAX(content_id)
                 )
                 SELECT cp.rel_path FROM conflict_paths cp",
            )
            .unwrap();
        let plan_lines: Vec<String> = plan_stmt
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let plan_joined = plan_lines.join(" | ");
        assert!(
            plan_joined.contains("COVERING INDEX idx_files_presence_rel_path_storage_content")
                && !plan_joined.contains("USE TEMP B-TREE FOR GROUP BY"),
            "expected covering index scan without temp B-tree, got: {plan_joined}"
        );
    }
}
