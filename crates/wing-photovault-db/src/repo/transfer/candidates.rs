use std::collections::HashSet;

use serde::Serialize;
use wing_photovault_core::model::{HashAlgorithm, MediaKind};

use crate::database::Database;
use crate::error::DbResult;
use crate::repo::escape_like_prefix_dir;
use crate::repo::file_ops::parse_hash_algo;
use crate::repo::storage::require_storage_key;

/// Candidate file selected for backup synchronization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BackupCandidateRow {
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
}

/// Candidate file selected for integrity verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StorageVerifyCandidateRow {
    pub file_id: i64,
    pub asset_id: Option<i64>,
    pub content_id: i64,
    pub storage_id: String,
    pub rel_path: String,
    pub byte_size: u64,
    pub mtime_ns: i64,
    pub hash_algo: HashAlgorithm,
    pub expected_hash: String,
    pub last_verified_at: Option<i64>,
}

fn parse_media_kind(raw: &str) -> MediaKind {
    match raw {
        "image" => MediaKind::Image,
        "raw" => MediaKind::Raw,
        "video" => MediaKind::Video,
        _ => MediaKind::Other,
    }
}

impl Database {
    /// Select present files whose `content_id` does not yet exist on `dst_storage_id` or its
    /// logical `dst_domain`, deduplicated per `content_id` preferring `hot > warm > archive > inbox > backup`.
    #[allow(clippy::too_many_arguments)]
    pub fn select_storage_backup_candidates(
        &self,
        dst_storage_id: &str,
        dst_domain: &str,
        src_storage_filter: Option<&str>,
        include_sidecars: bool,
        skip_exported: bool,
        limit: Option<usize>,
    ) -> DbResult<Vec<BackupCandidateRow>> {
        let dst_sk = require_storage_key(&self.conn, dst_storage_id)?;
        let src_sk_filter = match src_storage_filter {
            Some(sid) => Some(require_storage_key(&self.conn, sid)?),
            None => None,
        };

        let mut sql = String::from(
            "SELECT f.id, f.asset_id, f.content_id, s.id, s.tier, f.rel_path,
                    f.file_name, f.file_stem, f.ext, f.byte_size, f.mtime_ns, f.ctime_ns,
                    c.media_kind, c.format, f.role, c.hash_algo, c.hash_hex
             FROM files f
             JOIN storage_config s ON s.storage_key = f.storage_key
             JOIN contents c ON c.id = f.content_id
             WHERE f.presence = 'present'
               AND f.content_id IS NOT NULL
               AND f.role NOT IN ('quarantined', 'trashed', 'deleted')
               AND f.storage_key != ?
               AND NOT EXISTS (
                   SELECT 1
                   FROM files fb
                   JOIN storage_config sb ON sb.storage_key = fb.storage_key
                   WHERE fb.content_id = f.content_id
                     AND fb.presence = 'present'
                     AND (
                         fb.storage_key = ?
                         OR (
                             sb.tier = 'backup'
                             AND COALESCE(NULLIF(TRIM(sb.backup_domain), ''), NULLIF(TRIM(sb.failure_domain), ''), sb.id) = ?
                         )
                     )
               )",
        );
        let mut binds: Vec<rusqlite::types::Value> = vec![
            dst_sk.into(),
            dst_sk.into(),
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
                          AND (
                              fo.storage_key = ?
                              OR (
                                  so.tier = 'backup'
                                  AND COALESCE(NULLIF(TRIM(so.backup_domain), ''), NULLIF(TRIM(so.failure_domain), ''), so.id) = ?
                              )
                          )
                    )
                )",
            );
            binds.push(dst_sk.into());
            binds.push(dst_domain.to_string().into());
        }
        if let Some(src_sk) = src_sk_filter {
            sql.push_str(" AND f.storage_key = ?");
            binds.push(src_sk.into());
        }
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
            Ok(BackupCandidateRow {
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
                media_kind: parse_media_kind(&r.get::<_, String>(12)?),
                format: r.get(13)?,
                role: r.get(14)?,
                hash_algo: parse_hash_algo(&r.get::<_, String>(15)?),
                hash_hex: r.get(16)?,
            })
        })?;

        let mut seen_contents: HashSet<i64> = HashSet::new();
        let mut out = Vec::new();
        for row in rows {
            let item = row?;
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

    /// Select present files with recorded hashes on `storage_id` for integrity verification,
    /// prioritized by never-verified first, then oldest `last_verified_at` (UTC ns).
    pub fn select_storage_verify_candidates(
        &self,
        storage_id: &str,
        path_prefix: Option<&str>,
        older_than_ns: Option<i64>,
        limit: Option<usize>,
    ) -> DbResult<Vec<StorageVerifyCandidateRow>> {
        let sk = require_storage_key(&self.conn, storage_id)?;
        let mut sql = String::from(
            "SELECT f.id, f.asset_id, f.content_id, s.id, f.rel_path,
                    f.byte_size, f.mtime_ns, c.hash_algo, c.hash_hex, f.last_verified_at
             FROM files f
             JOIN storage_config s ON s.storage_key = f.storage_key
             JOIN contents c ON c.id = f.content_id
             WHERE f.storage_key = ?
               AND f.presence = 'present'
               AND f.content_id IS NOT NULL
               AND f.role NOT IN ('deleted', 'trashed', 'quarantined')",
        );
        let mut binds: Vec<rusqlite::types::Value> = vec![sk.into()];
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
        if let Some(cutoff) = older_than_ns {
            sql.push_str(" AND (f.last_verified_at IS NULL OR f.last_verified_at < ?)");
            binds.push(cutoff.into());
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
            Ok(StorageVerifyCandidateRow {
                file_id: r.get(0)?,
                asset_id: r.get(1)?,
                content_id: r.get(2)?,
                storage_id: r.get(3)?,
                rel_path: r.get(4)?,
                byte_size: r.get::<_, i64>(5)?.max(0) as u64,
                mtime_ns: r.get(6)?,
                hash_algo: parse_hash_algo(&r.get::<_, String>(7)?),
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
}
