use std::path::{Path, PathBuf};

use rusqlite::{params, OptionalExtension};
use wing_photovault_core::model::HashAlgorithm;

use crate::error::{DbError, DbResult};
use crate::repo::file_ops::{hash_file_with_algo, is_same_physical_file, ExpectedMount};
use crate::repo::storage::{
    ensure_path_contained_in_root, validate_safe_rel_path, IdentityRequirement, StoragePolicy,
};
use crate::Database;

/// Compare reservations even if the held file is offline or missing.
/// Windows compares names without expanding one character into several positions.
/// Keep character boundaries (ß must not consume SS) and use context-free mappings
/// so both σ and ς still match Σ. Existing files also get a physical identity check.
#[cfg(windows)]
pub(crate) fn rel_paths_case_eq(a: &str, b: &str) -> bool {
    a == b
        || (a.chars().count() == b.chars().count()
            && a.chars().zip(b.chars()).all(|(x, y)| {
                x == y
                    || x.to_uppercase().eq(y.to_uppercase())
                    || x.to_lowercase().eq(y.to_lowercase())
            }))
}

/// Keep the existing conservative expansion rules on other platforms.
#[cfg(not(windows))]
pub(crate) fn rel_paths_case_eq(a: &str, b: &str) -> bool {
    a == b
        || a.chars()
            .flat_map(char::to_uppercase)
            .eq(b.chars().flat_map(char::to_uppercase))
        || a.chars()
            .flat_map(char::to_lowercase)
            .eq(b.chars().flat_map(char::to_lowercase))
}

/// Defense-in-depth physical identity guard: if `target_path` currently exists on disk under
/// `root`, verify via OS file identity (`is_same_physical_file`) that it does NOT refer to the
/// same physical file as any active `retained` entry on `storage_key` (catches OS-specific path
/// equivalences such as Unicode normalization, NTFS 8.3 short names, or hard links).
pub(crate) fn ensure_physical_path_not_aliased_to_retained(
    conn: &rusqlite::Connection,
    storage_key: i64,
    storage_id: &str,
    root: &Path,
    target_path: &Path,
) -> DbResult<()> {
    if !target_path.try_exists()? {
        return Ok(());
    }
    let mut stmt = conn.prepare(
        "SELECT event_id, held_path FROM retained WHERE storage_key = ?1",
    )?;
    let rows = stmt.query_map(params![storage_key], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (ev_id, held_rel) = row?;
        if validate_safe_rel_path(&held_rel).is_err() {
            continue;
        }
        let held_full = root.join(&held_rel);
        if is_same_physical_file(target_path, &held_full)? {
            return Err(DbError::InvalidInput(format!(
                "refusing operation: '{}' refers to the same physical file as active retained event #{ev_id} ('{storage_id}:{held_rel}')",
                target_path.display()
            )));
        }
    }
    Ok(())
}

/// Refuse starting a new mutating retention operation if any open `journal_pending` entry
/// already targets the same `(storage_id, rel_path)` (Unicode case-insensitively) as source or dest.
pub(super) fn ensure_no_pending_journal_for_path(
    conn: &rusqlite::Connection,
    storage_id: &str,
    rel_path: &str,
    exclude_journal_id: Option<i64>,
) -> DbResult<()> {
    let mut stmt = conn.prepare(
        "SELECT h.id, h.op_type, h.state,
                h.src_storage_id, h.src_rel_path,
                h.dst_storage_id, h.dst_rel_path
         FROM journal_pending p
         JOIN journal_history h ON h.id = p.id
         WHERE (?1 IS NULL OR h.id != ?1)",
    )?;
    let rows = stmt.query_map(params![exclude_journal_id], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, Option<String>>(4)?,
            r.get::<_, Option<String>>(5)?,
            r.get::<_, Option<String>>(6)?,
        ))
    })?;
    for row in rows {
        let (jid, op_type, state, src_st, src_rel, dst_st, dst_rel) = row?;
        let src_hit = src_st.as_deref() == Some(storage_id)
            && src_rel
                .as_deref()
                .is_some_and(|p| rel_paths_case_eq(p, rel_path));
        let dst_hit = dst_st.as_deref() == Some(storage_id)
            && dst_rel
                .as_deref()
                .is_some_and(|p| rel_paths_case_eq(p, rel_path));
        if src_hit || dst_hit {
            return Err(DbError::InvalidInput(format!(
                "refusing operation on '{storage_id}:{rel_path}': incomplete journal entry #{jid} ('{op_type}', state='{state}') is still pending; run recovery before retrying"
            )));
        }
    }
    Ok(())
}

/// Shared reservation guard: refuse using `(storage_key, rel_path)` for any normal catalog
/// operation (`scan`, `ingest`, `backup`, `move`) while an active `retained` entry (even
/// unobserved or physically missing) reserves that path on the same storage (Unicode case-insensitively).
pub(crate) fn ensure_path_not_reserved_by_retained(
    conn: &rusqlite::Connection,
    storage_key: i64,
    storage_id: &str,
    rel_path: &str,
) -> DbResult<()> {
    let mut stmt = conn.prepare(
        "SELECT event_id, held_path FROM retained WHERE storage_key = ?1",
    )?;
    let rows = stmt.query_map(params![storage_key], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (ev_id, existing_held) = row?;
        if rel_paths_case_eq(&existing_held, rel_path) {
            return Err(DbError::InvalidInput(format!(
                "refusing operation: path '{storage_id}:{rel_path}' is reserved by active retained event #{ev_id} ('{existing_held}')"
            )));
        }
    }
    Ok(())
}

/// Guard against already-double-registered catalogs: refuse physically removing a retained file
/// (`restore`, `quarantine_to_trash`, `permanently_delete`) if a live `files` row currently
/// references the exact same `(storage_key, held_path)` (Unicode case-insensitively), so we never
/// silently delete a live cataloged file and leave a phantom `present` row behind.
pub(super) fn ensure_held_path_not_shadowed_by_live_file(
    conn: &rusqlite::Connection,
    storage_key: i64,
    storage_id: &str,
    held_path: &str,
) -> DbResult<()> {
    let mut stmt = conn.prepare(
        "SELECT id, rel_path, presence, role FROM files
         WHERE storage_key = ?1
           AND (presence = 'present' OR role NOT IN ('deleted', 'trashed', 'quarantined'))",
    )?;
    let rows = stmt.query_map(params![storage_key], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
        ))
    })?;
    for row in rows {
        let (fid, rel, presence, role) = row?;
        if rel_paths_case_eq(&rel, held_path) {
            return Err(DbError::InvalidInput(format!(
                "refusing to remove held path '{storage_id}:{held_path}': path is concurrently referenced by live catalog file #{fid} ('{rel}', presence='{presence}', role='{role}')"
            )));
        }
    }
    Ok(())
}

/// Check that `(storage_key, rel_path)` is NOT reserved by any active `retained` entry or any
/// `files` row (Unicode case-insensitively). Used for retention destinations (`put_to_retention` and
/// `move_quarantine_to_trash`) both before copy and inside the commit transaction.
pub(super) fn ensure_retention_dest_unreserved(
    conn: &rusqlite::Connection,
    storage_key: i64,
    storage_id: &str,
    held_rel_path: &str,
) -> DbResult<()> {
    ensure_path_not_reserved_by_retained(conn, storage_key, storage_id, held_rel_path)?;
    let mut stmt = conn.prepare(
        "SELECT id, rel_path, presence FROM files WHERE storage_key = ?1",
    )?;
    let rows = stmt.query_map(params![storage_key], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    for row in rows {
        let (fid, existing_rel, presence) = row?;
        if rel_paths_case_eq(&existing_rel, held_rel_path) {
            return Err(DbError::InvalidInput(format!(
                "refusing retention: destination '{storage_id}:{held_rel_path}' collides with catalog file #{fid} ('{existing_rel}', presence='{presence}')"
            )));
        }
    }
    Ok(())
}

/// Find any active `retained` entry whose `held_path` matches `rel_path` (Unicode case-insensitively)
/// on `storage_key`.
pub(super) fn find_retained_reservation(
    conn: &rusqlite::Connection,
    storage_key: i64,
    rel_path: &str,
) -> DbResult<Option<(i64, String)>> {
    let mut stmt = conn.prepare(
        "SELECT event_id, held_path FROM retained WHERE storage_key = ?1",
    )?;
    let rows = stmt.query_map(params![storage_key], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (ev_id, held) = row?;
        if rel_paths_case_eq(&held, rel_path) {
            return Ok(Some((ev_id, held)));
        }
    }
    Ok(None)
}

/// Find any `files` row on `storage_key` whose `rel_path` differs in spelling from `dst_rel_path`
/// but matches under Unicode case-folding.
pub(super) fn find_case_insensitive_file_collision(
    conn: &rusqlite::Connection,
    storage_key: i64,
    dst_rel_path: &str,
) -> DbResult<Option<String>> {
    let mut stmt = conn.prepare("SELECT rel_path FROM files WHERE storage_key = ?1")?;
    let rows = stmt.query_map(params![storage_key], |r| r.get::<_, String>(0))?;
    for row in rows {
        let existing = row?;
        if existing != dst_rel_path && rel_paths_case_eq(&existing, dst_rel_path) {
            return Ok(Some(existing));
        }
    }
    Ok(None)
}

#[derive(Debug, Clone)]
pub(super) struct VerifiedHealthyCopy {
    pub(super) file_id: i64,
    pub(super) storage_key: i64,
    pub(super) rel_path: String,
    expected_mount: ExpectedMount,
    full_path: PathBuf,
}

pub(super) fn count_other_present_copies(
    conn: &rusqlite::Connection,
    content_id: i64,
    exclude_file_id: Option<i64>,
) -> DbResult<i64> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM files
         WHERE content_id = ?1
           AND presence = 'present' AND last_verified_at IS NOT NULL
           AND role NOT IN ('deleted', 'trashed', 'quarantined')
           AND (?2 IS NULL OR id != ?2)",
        params![content_id, exclude_file_id],
        |r| r.get(0),
    )?)
}

pub(super) fn verify_content_matches_history_in_tx(
    conn: &rusqlite::Connection,
    content_id: i64,
    hash_algo: HashAlgorithm,
    hash_hex: &str,
    bytes: u64,
) -> DbResult<()> {
    let row: Option<(String, String, i64)> = conn
        .query_row(
            "SELECT hash_algo, hash_hex, byte_size FROM contents WHERE id = ?1",
            params![content_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((c_algo, c_hash, c_bytes)) = row else {
        return Err(DbError::InvalidInput(format!(
            "retention content_id #{content_id} does not exist in contents"
        )));
    };
    if c_algo != hash_algo.as_str() || c_hash != hash_hex || c_bytes != bytes as i64 {
        return Err(DbError::InvalidInput(format!(
            "retained identity mismatch against contents #{content_id}: expected {}:{}:{}, got {}:{}:{}",
            hash_algo.as_str(),
            hash_hex,
            bytes,
            c_algo,
            c_hash,
            c_bytes
        )));
    }
    Ok(())
}

impl Database {
    /// Locate and live-verify at least one independent healthy copy of `content_id` on the
    /// current `host_id` (verified mount/volume, contained path, distinct physical file from
    /// `exclude_held_path`, exact size + hash match, and no active pending journal referencing it).
    ///
    /// Offline, unmounted, mismatched, unreadable, or aliased candidates are skipped (Fail Closed
    /// toward preserving the retained copy).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn verify_independent_live_healthy_copy(
        &self,
        content_id: i64,
        hash_algo: HashAlgorithm,
        expected_hash: &str,
        expected_bytes: u64,
        exclude_held_path: &Path,
        host_id: &str,
        identity_req: IdentityRequirement,
        dry_run: bool,
    ) -> DbResult<Option<VerifiedHealthyCopy>> {
        let mut stmt = self.conn.prepare(
            "SELECT f.id, f.storage_key, s.id, f.rel_path
             FROM files f
             JOIN storage_config s ON s.storage_key = f.storage_key
             WHERE f.content_id = ?1
               AND f.presence = 'present'
               AND f.role NOT IN ('deleted', 'trashed', 'quarantined')
               AND NOT EXISTS (
                   SELECT 1 FROM journal_pending p WHERE p.file_id = f.id
               )
             ORDER BY f.id ASC",
        )?;
        let rows = stmt.query_map(params![content_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        let mut candidates = Vec::new();
        for row in rows {
            candidates.push(row?);
        }

        for (fid, sk, storage_id, rel_path) in candidates {
            if validate_safe_rel_path(&rel_path).is_err() {
                continue;
            }
            let Ok(assess) = self.verify_live_for_operation(
                &storage_id,
                host_id,
                StoragePolicy::ReadSource,
                identity_req,
                false,
                dry_run,
            ) else {
                continue;
            };
            let Some(root) = assess.root_path else {
                continue;
            };
            let Ok(full_path) = ensure_path_contained_in_root(&root, &rel_path, true) else {
                continue;
            };
            match is_same_physical_file(&full_path, exclude_held_path) {
                Ok(false) => {}
                _ => continue,
            }
            let Ok((actual_sz, actual_hash)) = hash_file_with_algo(&full_path, hash_algo) else {
                continue;
            };
            if actual_sz != expected_bytes || actual_hash != expected_hash {
                continue;
            }
            let expected_mount = ExpectedMount {
                storage_id,
                root_path: root,
                expected_volume_id: assess.storage.volume_id,
            };
            if self
                .reverify_expected_mount_live(
                    &expected_mount,
                    host_id,
                    StoragePolicy::ReadSource,
                    identity_req,
                    false,
                    dry_run,
                )
                .is_err()
            {
                continue;
            }
            return Ok(Some(VerifiedHealthyCopy {
                file_id: fid,
                storage_key: sk,
                rel_path,
                expected_mount,
                full_path,
            }));
        }
        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn reverify_healthy_copy_live(
        &self,
        copy: &VerifiedHealthyCopy,
        hash_algo: HashAlgorithm,
        expected_hash: &str,
        expected_bytes: u64,
        exclude_held_path: &Path,
        host_id: &str,
        identity_req: IdentityRequirement,
    ) -> DbResult<()> {
        self.reverify_expected_mount_live(
            &copy.expected_mount,
            host_id,
            StoragePolicy::ReadSource,
            identity_req,
            false,
            false,
        )?;
        ensure_path_contained_in_root(&copy.expected_mount.root_path, &copy.rel_path, true)?;
        if is_same_physical_file(&copy.full_path, exclude_held_path)? {
            return Err(DbError::InvalidInput(
                "refusing permanent delete: backup copy became aliased to held entity".into(),
            ));
        }
        let (sz, hash) = hash_file_with_algo(&copy.full_path, hash_algo)?;
        if sz != expected_bytes || hash != expected_hash {
            return Err(DbError::InvalidInput(format!(
                "refusing permanent delete: verified independent copy #{} changed before deletion (expected {expected_bytes}:{expected_hash}, got {sz}:{hash})",
                copy.file_id
            )));
        }
        Ok(())
    }
}
