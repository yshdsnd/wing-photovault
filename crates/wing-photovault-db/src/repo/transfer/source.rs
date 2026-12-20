use rusqlite::{params, OptionalExtension};
use wing_photovault_core::model::HashAlgorithm;

use crate::error::{DbError, DbResult};
use crate::model::{JournalEntryInput, JournalOpType, JournalState};
use crate::repo::file_ops::parse_hash_algo;
use crate::repo::retention::ensure_path_not_reserved_by_retained;
use crate::repo::storage::validate_safe_rel_path;

#[derive(Debug, Clone)]
pub(super) struct SourceFileMeta {
    pub(super) file_id: i64,
    pub(super) storage_id: String,
    pub(super) rel_path: String,
    pub(super) byte_size: u64,
    pub(super) mtime_ns: i64,
    pub(super) ctime_ns: Option<i64>,
    pub(super) content_id: i64,
    pub(super) asset_id: Option<i64>,
    pub(super) hash_algo: HashAlgorithm,
    pub(super) hash_hex: String,
}

impl SourceFileMeta {
    /// Build a `Planned` journal entry for transferring this source file to `(dst_storage_id, dst_rel_path)`.
    pub(super) fn planned_journal_entry(
        &self,
        op_group_id: &str,
        op_type: JournalOpType,
        host_id: &str,
        dst_storage_id: &str,
        dst_rel_path: &str,
    ) -> JournalEntryInput {
        JournalEntryInput::new(op_group_id, op_type, JournalState::Planned)
            .with_host(host_id)
            .with_asset_id(self.asset_id)
            .with_file_id(Some(self.file_id))
            .with_src(Some(self.storage_id.clone()), Some(self.rel_path.clone()))
            .with_dst(
                Some(dst_storage_id.to_string()),
                Some(dst_rel_path.to_string()),
            )
            .with_expected_hash(self.hash_algo.as_str(), Some(self.hash_hex.clone()))
            .with_byte_size(self.byte_size)
    }
}

pub(super) fn load_source_file_meta(
    conn: &rusqlite::Connection,
    file_id: i64,
) -> DbResult<SourceFileMeta> {
    let row = conn
        .query_row(
            "SELECT f.id, f.storage_key, s.id, f.rel_path, f.role, f.presence,
                    f.byte_size, f.mtime_ns, f.ctime_ns, f.content_id, f.asset_id,
                    c.hash_algo, c.hash_hex
             FROM files f
             JOIN storage_config s ON s.storage_key = f.storage_key
             LEFT JOIN contents c ON c.id = f.content_id
             WHERE f.id = ?1",
            params![file_id],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, Option<i64>>(8)?,
                    r.get::<_, Option<i64>>(9)?,
                    r.get::<_, Option<i64>>(10)?,
                    r.get::<_, Option<String>>(11)?,
                    r.get::<_, Option<String>>(12)?,
                ))
            },
        )
        .optional()?;
    let Some((
        id,
        _storage_key,
        storage_id,
        rel_path,
        role,
        presence,
        byte_size,
        mtime_ns,
        ctime_ns,
        content_id_opt,
        asset_id,
        algo_opt,
        hash_opt,
    )) = row
    else {
        return Err(DbError::InvalidInput(format!(
            "unknown source file_id #{file_id}"
        )));
    };
    if presence != "present" {
        return Err(DbError::InvalidInput(format!(
            "refusing operation on file #{file_id} ('{storage_id}:{rel_path}'): presence is '{presence}', expected 'present'"
        )));
    }
    if matches!(role.as_str(), "deleted" | "trashed" | "quarantined") {
        return Err(DbError::InvalidInput(format!(
            "refusing operation on file #{file_id} ('{storage_id}:{rel_path}'): ineligible role '{role}'"
        )));
    }
    let Some(content_id) = content_id_opt else {
        return Err(DbError::InvalidInput(format!(
            "refusing operation on file #{file_id}: missing content_id"
        )));
    };
    let (Some(algo_str), Some(hash_hex)) = (algo_opt, hash_opt) else {
        return Err(DbError::InvalidInput(format!(
            "refusing operation on file #{file_id}: missing recorded content hash"
        )));
    };
    validate_safe_rel_path(&rel_path)?;
    Ok(SourceFileMeta {
        file_id: id,
        storage_id,
        rel_path,
        byte_size: byte_size.max(0) as u64,
        mtime_ns,
        ctime_ns,
        content_id,
        asset_id,
        hash_algo: parse_hash_algo(&algo_str),
        hash_hex,
    })
}

/// Fail closed if the catalog already records a different `content_id` at `(dst_sk, dst_rel_path)`
/// (even if its physical file was deleted on disk).
pub(super) fn check_dst_catalog_conflict(
    conn: &rusqlite::Connection,
    dst_sk: i64,
    dst_storage_id: &str,
    dst_rel_path: &str,
    expected_content_id: i64,
    exclude_file_id: Option<i64>,
) -> DbResult<()> {
    ensure_path_not_reserved_by_retained(conn, dst_sk, dst_storage_id, dst_rel_path)?;
    let existing: Option<(i64, Option<i64>, String)> = conn
        .query_row(
            "SELECT id, content_id, presence FROM files
             WHERE storage_key = ?1 AND rel_path = ?2 AND (?3 IS NULL OR id != ?3)",
            params![dst_sk, dst_rel_path, exclude_file_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    if let Some((dst_fid, other_cid, presence)) = existing {
        if other_cid != Some(expected_content_id) {
            return Err(DbError::InvalidInput(format!(
                "refusing operation: catalog destination '{dst_storage_id}:{dst_rel_path}' (file #{dst_fid}, presence '{presence}') already references differing content_id {other_cid:?} (expected {expected_content_id})"
            )));
        }
    }
    Ok(())
}
