use super::*;

impl Catalog {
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
            "SELECT f.id, f.asset_id, f.content_id, (SELECT id FROM storage_config WHERE storage_key=f.storage_key), s.tier, f.rel_path,
                    f.file_name, f.file_stem, f.ext, f.byte_size, f.mtime_ns, f.ctime_ns,
                    c.media_kind, c.format, f.role, c.hash_algo, c.hash_hex, c.partial_hash
             FROM files f
             JOIN storage_config s ON s.storage_key = f.storage_key
             JOIN contents c ON c.id = f.content_id
             WHERE f.presence = 'present'
               AND f.content_id IS NOT NULL
               AND f.role NOT IN ('quarantined', 'trashed', 'deleted')
               AND (SELECT id FROM storage_config WHERE storage_key=f.storage_key) != ?
               AND NOT EXISTS (
                   SELECT 1
                   FROM files fb
                   JOIN storage_config sb ON sb.storage_key = fb.storage_key
                   WHERE fb.content_id = f.content_id
                     AND fb.presence = 'present'
                     AND ((SELECT id FROM storage_config WHERE storage_key=fb.storage_key) = ? OR (sb.tier = 'backup' AND COALESCE(NULLIF(TRIM(sb.backup_domain), ''), NULLIF(TRIM(sb.failure_domain), ''), sb.id) = ?))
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
                        JOIN storage_config so ON so.storage_key = fo.storage_key
                        WHERE fo.asset_id = f.asset_id
                          AND fo.presence = 'present'
                          AND fo.role NOT IN ('exported', 'sidecar', 'quarantined', 'trashed', 'deleted')
                          AND ((SELECT id FROM storage_config WHERE storage_key=fo.storage_key) = ? OR (so.tier = 'backup' AND COALESCE(NULLIF(TRIM(so.backup_domain), ''), NULLIF(TRIM(so.failure_domain), ''), so.id) = ?))
                    )
                )",
            );
            binds.push(dst_storage_id.to_string().into());
            binds.push(dst_domain.to_string().into());
        }
        if let Some(src) = src_storage_filter {
            sql.push_str(
                " AND (SELECT id FROM storage_config WHERE storage_key=f.storage_key) = ?",
            );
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

        let mut stmt = self.inner.conn.prepare(&sql)?;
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
            "SELECT f.id, f.asset_id, f.content_id, (SELECT id FROM storage_config WHERE storage_key=f.storage_key), s.tier, f.rel_path,
                    f.file_name, f.file_stem, f.ext, f.byte_size, f.mtime_ns, f.ctime_ns,
                    c.media_kind, c.format, f.role, c.hash_algo, c.hash_hex, c.partial_hash
             FROM files f
             JOIN storage_config s ON s.storage_key = f.storage_key
             JOIN contents c ON c.id = f.content_id
             LEFT JOIN assets a ON a.id = f.asset_id
             WHERE (SELECT id FROM storage_config WHERE storage_key=f.storage_key) = ?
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

        let mut stmt = self.inner.conn.prepare(&sql)?;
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

    pub fn select_verify_candidates_with_path(
        &self,
        storage_id: &str,
        path_prefix: Option<&str>,
        older_than_iso: Option<&str>,
        limit: Option<usize>,
    ) -> DbResult<Vec<VerifyCandidateRow>> {
        let mut sql = String::from(
            "SELECT f.id, f.asset_id, f.content_id, (SELECT id FROM storage_config WHERE storage_key=f.storage_key), f.rel_path,
                    f.byte_size, f.mtime_ns, c.hash_algo, c.hash_hex, f.last_verified_at
             FROM files f
             JOIN contents c ON c.id = f.content_id
             WHERE (SELECT id FROM storage_config WHERE storage_key=f.storage_key) = ?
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
            binds.push(crate::repo::parse_rfc3339_utc_input(cutoff)?.into());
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

        let mut stmt = self.inner.conn.prepare(&sql)?;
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
                last_verified_at: r.get::<_, Option<i64>>(9)?.map(format_utc_ns),
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn record_verify_ok_batch(&mut self, file_ids: &[i64]) -> DbResult<u64> {
        if file_ids.is_empty() {
            return Ok(0);
        }
        let now = now_utc_ns()?;
        let tx = self.inner.conn.transaction()?;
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
            .map(|p| {
                p.replace('\\', "/")
                    .trim_end_matches('*')
                    .to_ascii_lowercase()
            })
            .filter(|p| !p.is_empty());

        let mut stmt = self.inner.conn.prepare(
            "WITH conflict_paths AS (
                 SELECT rel_path
                 FROM files
                 WHERE presence = 'present'
                   AND content_id IS NOT NULL
                 GROUP BY rel_path
                 HAVING MIN(content_id) != MAX(content_id)
             )
             SELECT
                s.id, s.asset_id, s.content_id, (SELECT id FROM storage_config WHERE storage_key=s.storage_key), s.rel_path,
                s.role, s.presence, s.byte_size, s.mtime_ns,
                sc.hash_algo, sc.hash_hex, sa.width, sa.height, sa.captured_at, sa.camera_model,
                d.id, d.asset_id, d.content_id, (SELECT id FROM storage_config WHERE storage_key=d.storage_key), d.rel_path,
                d.role, d.presence, d.byte_size, d.mtime_ns,
                dc.hash_algo, dc.hash_hex, da.width, da.height, da.captured_at, da.camera_model
             FROM conflict_paths cp
             JOIN files s
               ON s.rel_path = cp.rel_path
              AND s.presence = 'present'
              AND s.content_id IS NOT NULL
             JOIN files d
               ON d.rel_path = cp.rel_path
              AND (SELECT id FROM storage_config WHERE storage_key=d.storage_key) != (SELECT id FROM storage_config WHERE storage_key=s.storage_key)
              AND d.presence = 'present'
              AND d.content_id IS NOT NULL
              AND d.content_id != s.content_id
             LEFT JOIN contents sc ON sc.id = s.content_id
             LEFT JOIN assets sa ON sa.id = s.asset_id
             LEFT JOIN contents dc ON dc.id = d.content_id
             LEFT JOIN assets da ON da.id = d.asset_id
             ORDER BY (SELECT id FROM storage_config WHERE storage_key=s.storage_key) ASC, (SELECT id FROM storage_config WHERE storage_key=d.storage_key) ASC, s.rel_path ASC",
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

    pub fn list_same_path_conflicts(
        &self,
        src_storage_id: &str,
        dst_storage_id: &str,
        path_prefix: Option<&str>,
    ) -> DbResult<Vec<(ConflictFileDetail, ConflictFileDetail)>> {
        let norm_prefix = path_prefix
            .map(|p| {
                p.replace('\\', "/")
                    .trim_end_matches('*')
                    .to_ascii_lowercase()
            })
            .filter(|p| !p.is_empty());

        let mut stmt = self.inner.conn.prepare(
            "WITH conflict_paths AS (
                 SELECT rel_path
                 FROM files
                 WHERE presence = 'present'
                   AND content_id IS NOT NULL
                   AND (SELECT id FROM storage_config WHERE storage_key=files.storage_key) IN (?1, ?2)
                 GROUP BY rel_path
                 HAVING MIN(content_id) != MAX(content_id)
             )
             SELECT
                s.id, s.asset_id, s.content_id, (SELECT id FROM storage_config WHERE storage_key=s.storage_key), s.rel_path,
                s.role, s.presence, s.byte_size, s.mtime_ns,
                sc.hash_algo, sc.hash_hex, sa.width, sa.height, sa.captured_at, sa.camera_model,
                d.id, d.asset_id, d.content_id, (SELECT id FROM storage_config WHERE storage_key=d.storage_key), d.rel_path,
                d.role, d.presence, d.byte_size, d.mtime_ns,
                dc.hash_algo, dc.hash_hex, da.width, da.height, da.captured_at, da.camera_model
             FROM conflict_paths cp
             JOIN files s
               ON (SELECT id FROM storage_config WHERE storage_key=s.storage_key) = ?1
              AND s.rel_path = cp.rel_path
              AND s.presence = 'present'
             JOIN files d
               ON (SELECT id FROM storage_config WHERE storage_key=d.storage_key) = ?2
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

    pub fn get_file_conflict_detail(
        &self,
        storage_id: &str,
        rel_path: &str,
    ) -> DbResult<Option<ConflictFileDetail>> {
        self.inner.conn
            .query_row(
                "SELECT f.id, f.asset_id, f.content_id, (SELECT id FROM storage_config WHERE storage_key=f.storage_key), f.rel_path,
                        f.role, f.presence, f.byte_size, f.mtime_ns,
                        c.hash_algo, c.hash_hex,
                        a.width, a.height, a.captured_at, a.camera_model
                 FROM files f
                 LEFT JOIN contents c ON c.id = f.content_id
                 LEFT JOIN assets a ON a.id = f.asset_id
                 WHERE (SELECT id FROM storage_config WHERE storage_key=f.storage_key) = ?1 AND f.rel_path = ?2",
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

    pub fn list_backup_copies_for_content(
        &self,
        content_id: i64,
    ) -> DbResult<Vec<BackupCopyLocation>> {
        let mut stmt = self.inner.conn.prepare(
            "SELECT f.id, (SELECT id FROM storage_config WHERE storage_key=f.storage_key), f.rel_path, f.byte_size
             FROM files f
             JOIN storage_config s ON s.storage_key = f.storage_key
             WHERE f.content_id = ?1
               AND f.presence = 'present'
               AND f.role NOT IN ('quarantined', 'trashed', 'deleted')
               AND s.tier = 'backup'
             ORDER BY (SELECT id FROM storage_config WHERE storage_key=f.storage_key) ASC, f.id ASC",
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
    pub fn resolve_delete_candidates(
        &self,
        file_ids: &[i64],
        asset_ids: &[i64],
        storage_and_path: Option<(&str, &str)>,
        storage_filter: Option<&str>,
    ) -> DbResult<Vec<DeleteCandidateRow>> {
        let mut out: Vec<DeleteCandidateRow> = Vec::new();
        let mut seen: HashSet<i64> = HashSet::new();

        let base_select = "SELECT f.id, f.asset_id, f.content_id, (SELECT id FROM storage_config WHERE storage_key=f.storage_key), f.rel_path,
                                  f.role, f.presence, f.byte_size, c.hash_algo, c.hash_hex,
                                  CASE
                                      WHEN f.content_id IS NULL THEN 1
                                      ELSE (SELECT COUNT(*) FROM files fc WHERE fc.content_id = f.content_id AND fc.presence = 'present')
                                  END AS total_copies
                           FROM files f
                           LEFT JOIN contents c ON c.id = f.content_id";

        let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<DeleteCandidateRow> {
            Ok(DeleteCandidateRow {
                file_id: r.get(0)?,
                asset_id: r.get(1)?,
                content_id: r.get(2)?,
                storage_id: r.get(3)?,
                rel_path: r.get(4)?,
                role: r.get(5)?,
                presence: r.get(6)?,
                byte_size: r.get(7)?,
                hash_algo: r.get(8)?,
                hash_hex: r.get(9)?,
                total_present_copies_of_content: r.get(10)?,
            })
        };

        for &fid in file_ids {
            let sql = format!("{base_select} WHERE f.id = ?1");
            if let Some(row) = self
                .inner
                .conn
                .query_row(&sql, params![fid], map_row)
                .optional()?
            {
                if seen.insert(row.file_id) {
                    out.push(row);
                }
            }
        }

        for &aid in asset_ids {
            let mut sql = format!("{base_select} WHERE f.asset_id = ?1 AND f.presence = 'present'");
            let mut binds: Vec<rusqlite::types::Value> = vec![aid.into()];
            if let Some(st) = storage_filter {
                sql.push_str(
                    " AND (SELECT id FROM storage_config WHERE storage_key=f.storage_key) = ?2",
                );
                binds.push(st.to_string().into());
            }
            sql.push_str(" ORDER BY (SELECT id FROM storage_config WHERE storage_key=f.storage_key) ASC, f.rel_path ASC");
            let mut stmt = self.inner.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(binds), map_row)?;
            for row in rows {
                let r = row?;
                if seen.insert(r.file_id) {
                    out.push(r);
                }
            }
        }

        if let Some((st, rel)) = storage_and_path {
            let norm_rel = rel.replace('\\', "/");
            let sql = format!(
                "{base_select} WHERE (SELECT id FROM storage_config WHERE storage_key=f.storage_key) = ?1 AND (f.rel_path = ?2 OR LOWER(f.rel_path) = LOWER(?2))"
            );
            let mut stmt = self.inner.conn.prepare(&sql)?;
            let rows = stmt.query_map(params![st, norm_rel], map_row)?;
            for row in rows {
                let r = row?;
                if seen.insert(r.file_id) {
                    out.push(r);
                }
            }
        }

        out.sort_by(|a, b| {
            a.storage_id
                .cmp(&b.storage_id)
                .then_with(|| a.rel_path.cmp(&b.rel_path))
                .then_with(|| a.file_id.cmp(&b.file_id))
        });
        Ok(out)
    }

    pub fn select_move_candidates_range(
        &self,
        src_storage_id: &str,
        path_prefix: Option<&str>,
        year: Option<&str>,
        from_date: Option<&str>,
        to_date: Option<&str>,
    ) -> DbResult<Vec<MoveCandidateRow>> {
        let mut sql = String::from(
            "SELECT f.id, f.asset_id, f.content_id, (SELECT id FROM storage_config WHERE storage_key=f.storage_key), f.rel_path, f.role, f.byte_size,
                    COALESCE(c.hash_algo, 'blake3'), c.hash_hex,
                    CASE
                        WHEN f.content_id IS NULL THEN 0
                        WHEN EXISTS (
                            SELECT 1
                            FROM files fb
                            JOIN storage_config sb ON sb.storage_key = fb.storage_key
                            WHERE fb.content_id = f.content_id
                              AND fb.presence = 'present'
                              AND sb.tier = 'backup'
                        ) THEN 1
                        ELSE 0
                    END AS is_backed_up,
                    COALESCE(a.hot_pinned, 0) AS is_hot_pinned,
                    a.captured_at
             FROM files f
             LEFT JOIN contents c ON c.id = f.content_id
             LEFT JOIN assets a ON a.id = f.asset_id
             WHERE (SELECT id FROM storage_config WHERE storage_key=f.storage_key) = ?1
               AND f.presence = 'present'
               AND f.role NOT IN ('quarantined', 'trashed', 'deleted')",
        );
        let mut binds: Vec<rusqlite::types::Value> = vec![src_storage_id.to_string().into()];

        if let Some(prefix) = path_prefix.map(str::trim).filter(|s| !s.is_empty()) {
            let norm = prefix.replace('\\', "/").trim_matches('/').to_string();
            if !norm.is_empty() {
                sql.push_str(" AND (LOWER(f.rel_path) = LOWER(?) OR LOWER(f.rel_path) LIKE LOWER(?) ESCAPE '\\')");
                let mut escaped = String::with_capacity(norm.len() + 2);
                for ch in norm.chars() {
                    if matches!(ch, '\\' | '%' | '_') {
                        escaped.push('\\');
                    }
                    escaped.push(ch);
                }
                escaped.push_str("/%");
                binds.push(norm.into());
                binds.push(escaped.into());
            }
        }

        if let Some(y) = year.map(str::trim).filter(|s| !s.is_empty()) {
            sql.push_str(" AND substr(a.captured_at, 1, 4) = ?");
            binds.push(y.to_string().into());
        }
        if let Some(from) = from_date.map(str::trim).filter(|s| !s.is_empty()) {
            sql.push_str(" AND a.captured_at >= ?");
            binds.push(from.to_string().into());
        }
        if let Some(to) = to_date.map(str::trim).filter(|s| !s.is_empty()) {
            sql.push_str(" AND a.captured_at <= ?");
            binds.push(to.to_string().into());
        }

        sql.push_str(" ORDER BY COALESCE(a.captured_at, '9999') ASC, f.rel_path ASC, f.id ASC");

        let mut stmt = self.inner.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(binds), |r| {
            let rel_path: String = r.get(4)?;
            let folder = extract_event_folder(&rel_path);
            Ok(MoveCandidateRow {
                file_id: r.get(0)?,
                asset_id: r.get(1)?,
                content_id: r.get(2)?,
                storage_id: r.get(3)?,
                rel_path,
                folder,
                role: r.get(5)?,
                byte_size: r.get(6)?,
                hash_algo: r.get(7)?,
                hash_hex: r.get(8)?,
                is_backed_up: r.get::<_, i64>(9)? != 0,
                is_hot_pinned: r.get::<_, i64>(10)? != 0,
                captured_at: r.get(11)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn resolve_copy_candidates(
        &self,
        matched_rows: &[FindRow],
        with_companions: bool,
    ) -> DbResult<Vec<CopyCandidateRow>> {
        if matched_rows.is_empty() {
            return Ok(Vec::new());
        }

        let mut seen_file_ids: HashSet<i64> = HashSet::new();
        let mut results: Vec<CopyCandidateRow> = Vec::new();

        let mut query_by_file_id = self.inner.conn.prepare(
            "SELECT f.id, f.asset_id, f.content_id, (SELECT id FROM storage_config WHERE storage_key=f.storage_key), s.tier,
                    f.rel_path, f.role, COALESCE(c.format, f.ext), f.byte_size,
                    COALESCE(c.hash_algo, 'blake3'), c.hash_hex
             FROM files f
             JOIN storage_config s ON s.storage_key = f.storage_key
             LEFT JOIN contents c ON c.id = f.content_id
             WHERE f.id = ?1 AND f.presence = 'present'",
        )?;
        let mut query_by_asset_id = self.inner.conn.prepare(
            "SELECT f.id, f.asset_id, f.content_id, (SELECT id FROM storage_config WHERE storage_key=f.storage_key), s.tier,
                    f.rel_path, f.role, COALESCE(c.format, f.ext), f.byte_size,
                    COALESCE(c.hash_algo, 'blake3'), c.hash_hex
             FROM files f
             JOIN storage_config s ON s.storage_key = f.storage_key
             LEFT JOIN contents c ON c.id = f.content_id
             WHERE f.asset_id = ?1 AND f.presence = 'present'
             ORDER BY s.priority DESC,
                      CASE s.tier WHEN 'hot' THEN 0 WHEN 'warm' THEN 1 WHEN 'archive' THEN 2 WHEN 'inbox' THEN 3 WHEN 'backup' THEN 4 ELSE 5 END,
                      f.id ASC",
        )?;

        let mut seen_assets: HashSet<i64> = HashSet::new();
        for row in matched_rows {
            if with_companions {
                if let Some(aid) = row.asset_id {
                    if seen_assets.insert(aid) {
                        let mapped = query_by_asset_id.query_map(params![aid], |r| {
                            Ok(CopyCandidateRow {
                                file_id: r.get(0)?,
                                asset_id: r.get(1)?,
                                content_id: r.get(2)?,
                                storage_id: r.get(3)?,
                                storage_tier: r.get(4)?,
                                rel_path: r.get(5)?,
                                role: r.get(6)?,
                                format: r.get(7)?,
                                byte_size: r.get(8)?,
                                hash_algo: r.get(9)?,
                                hash_hex: r.get(10)?,
                            })
                        })?;
                        for item in mapped {
                            let c = item?;
                            if seen_file_ids.insert(c.file_id) {
                                results.push(c);
                            }
                        }
                    }
                    continue;
                }
            }

            if seen_file_ids.insert(row.file_id) {
                if let Some(c) = query_by_file_id
                    .query_row(params![row.file_id], |r| {
                        Ok(CopyCandidateRow {
                            file_id: r.get(0)?,
                            asset_id: r.get(1)?,
                            content_id: r.get(2)?,
                            storage_id: r.get(3)?,
                            storage_tier: r.get(4)?,
                            rel_path: r.get(5)?,
                            role: r.get(6)?,
                            format: r.get(7)?,
                            byte_size: r.get(8)?,
                            hash_algo: r.get(9)?,
                            hash_hex: r.get(10)?,
                        })
                    })
                    .optional()?
                {
                    results.push(c);
                }
            }
        }

        Ok(results)
    }
}
