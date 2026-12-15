//! D8: Schema v11 host-scoped `backup`, `verify`, and `move` operations unified on
//! D3a live mount observation (`verify_live_for_operation`) and D10a journal tracking.
//!
//! Design contract: `docs/ROADMAP.md` §5-4 (D8 / Issue #70), `docs/schema-v11.md`,
//! and `GEMINI.md` safety invariants:
//! - Always verify live host mount & volume identity BEFORE and RIGHT BEFORE critical steps.
//! - Never lose originals: copy -> flush -> verify (size + hash) -> journal -> commit -> remove.
//! - Never overwrite differing content (including TOCTOU re-measurement on concurrent arrival).
//! - Offline / mid-operation disconnect / volume mismatch is NEVER `missing` or `corrupted`.
//! - Respect `read_only`, `external`, `sealed`, and `retired` storages (Fail Closed).
//! - Enforce destination free-space requirement (`required_bytes + min_free_bytes`) before writes.
//! - `dry_run = true` enforces identical live authorization & free-space checks with ZERO DB or disk mutations.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::Path;

use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::Serialize;
use uuid::Uuid;
use wing_photovault_core::hashing::hash_file;
use wing_photovault_core::model::{HashAlgorithm, MediaKind};
use wing_photovault_core::platform::available_disk_bytes;

use crate::error::{DbError, DbResult};
use crate::repo::{JournalEntryInput, JournalOpType, JournalState};
use crate::v11::assets::bump_v11_catalog_generation;
use crate::v11::storage::{IdentityRequirement, V11StoragePolicy};
use crate::v11::time::now_utc_ns;
use crate::v11::V11Database;

// ---------------------------------------------------------------------------
// Public Types
// ---------------------------------------------------------------------------

/// Candidate file selected for v11 backup synchronization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct V11BackupCandidateRow {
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

/// Request for host-verified v11 backup of a single cataloged file to a managed backup storage.
#[derive(Debug, Clone)]
pub struct V11BackupFileRequest<'a> {
    pub op_group_id: &'a str,
    pub host_id: &'a str,
    pub file_id: i64,
    pub dst_storage_id: &'a str,
    pub dst_rel_path: &'a str,
    pub dst_sealed: bool,
    pub min_free_bytes: u64,
    /// Optional free-space override (for deterministic testing or caller-supplied probing).
    pub available_bytes_override: Option<u64>,
    pub identity_req: IdentityRequirement,
    pub dry_run: bool,
}

/// Result of a single v11 backup operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct V11BackupFileOutcome {
    pub dry_run: bool,
    pub already_present_identical: bool,
    pub dst_file_id: Option<i64>,
    pub journal_id: Option<i64>,
    pub hash_algo: HashAlgorithm,
    pub hash_hex: String,
    pub byte_size: u64,
}

/// Candidate file selected for v11 integrity verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct V11VerifyCandidateRow {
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

/// Request for host-verified v11 integrity verification on a storage.
#[derive(Debug, Clone)]
pub struct V11VerifyStorageRequest<'a> {
    pub host_id: &'a str,
    pub storage_id: &'a str,
    pub path_prefix: Option<&'a str>,
    pub older_than_ns: Option<i64>,
    pub limit: Option<usize>,
    /// When `true` (and `dry_run == false`), confirmed missing/corrupted files on an online,
    /// volume-verified storage are marked `missing` / `corrupted` in `files`.
    pub mark_anomalies: bool,
    pub identity_req: IdentityRequirement,
    pub dry_run: bool,
}

/// Per-file anomaly recorded during v11 verification (only when storage remained online & verified).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct V11VerifyAnomaly {
    pub file_id: i64,
    pub rel_path: String,
    pub kind: String, // "missing" | "corrupted"
    pub expected_hash: String,
    pub actual_hash: Option<String>,
    pub expected_size: u64,
    pub actual_size: Option<u64>,
}

/// Summary report of v11 integrity verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct V11VerifyReport {
    pub dry_run: bool,
    pub checked: u64,
    pub verified_ok: u64,
    pub missing: u64,
    pub corrupted: u64,
    pub anomalies: Vec<V11VerifyAnomaly>,
}

/// Request for host-verified v11 tier move of a single cataloged file.
#[derive(Debug, Clone)]
pub struct V11MoveFileRequest<'a> {
    pub op_group_id: &'a str,
    pub host_id: &'a str,
    pub file_id: i64,
    pub dst_storage_id: &'a str,
    pub dst_rel_path: &'a str,
    pub min_free_bytes: u64,
    /// Optional free-space override (for deterministic testing or caller-supplied probing).
    pub available_bytes_override: Option<u64>,
    pub identity_req: IdentityRequirement,
    pub dry_run: bool,
}

/// Result of a single v11 tier move operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct V11MoveFileOutcome {
    pub dry_run: bool,
    pub asset_id: Option<i64>,
    pub resulting_file_id: i64,
    pub journal_id: Option<i64>,
    pub hash_algo: HashAlgorithm,
    pub hash_hex: String,
    pub byte_size: u64,
}

// ---------------------------------------------------------------------------
// Internal Helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct SourceFileMeta {
    file_id: i64,
    storage_id: String,
    rel_path: String,
    byte_size: u64,
    mtime_ns: i64,
    ctime_ns: Option<i64>,
    content_id: i64,
    asset_id: Option<i64>,
    hash_algo: HashAlgorithm,
    hash_hex: String,
}

fn validate_safe_rel_path(rel_path: &str) -> DbResult<()> {
    if rel_path.is_empty()
        || rel_path.len() > 4096
        || rel_path.starts_with('/')
        || rel_path.starts_with('\\')
        || rel_path.contains('\0')
        || rel_path.contains('\\')
        || rel_path.contains(':')
    {
        return Err(DbError::InvalidInput(format!(
            "unsafe destination rel_path '{rel_path}'"
        )));
    }
    for comp in rel_path.split('/') {
        if comp.is_empty() || comp == "." || comp == ".." {
            return Err(DbError::InvalidInput(format!(
                "unsafe path component in destination rel_path '{rel_path}'"
            )));
        }
    }
    Ok(())
}

fn split_rel_path_parts(rel_path: &str) -> (String, String, String) {
    let file_name = rel_path.rsplit('/').next().unwrap_or(rel_path).to_string();
    let (file_stem, ext) = match file_name.rfind('.') {
        Some(idx) if idx > 0 => (file_name[..idx].to_string(), file_name[idx..].to_string()),
        _ => (file_name.clone(), String::new()),
    };
    (file_name, file_stem, ext)
}

fn parse_hash_algo(raw: &str) -> HashAlgorithm {
    match raw {
        "sha256" => HashAlgorithm::Sha256,
        _ => HashAlgorithm::Blake3,
    }
}

fn parse_media_kind(raw: &str) -> MediaKind {
    match raw {
        "image" => MediaKind::Image,
        "raw" => MediaKind::Raw,
        "video" => MediaKind::Video,
        _ => MediaKind::Other,
    }
}

fn hash_file_with_algo(path: &Path, algo: HashAlgorithm) -> DbResult<(u64, String)> {
    let out = hash_file(path, algo, false)
        .map_err(|e| DbError::InvalidInput(format!("failed to hash '{}': {e}", path.display())))?;
    Ok((out.bytes_read, out.hash_hex))
}

fn escape_like_prefix_dir(trimmed: &str) -> String {
    let mut out = String::with_capacity(trimmed.len() + 2);
    for ch in trimmed.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            other => out.push(other),
        }
    }
    out.push_str("/%");
    out
}

fn resolve_storage_key(conn: &rusqlite::Connection, storage_id: &str) -> DbResult<i64> {
    conn.query_row(
        "SELECT storage_key FROM storage_config WHERE id = ?1",
        params![storage_id],
        |r| r.get(0),
    )
    .optional()?
    .ok_or_else(|| DbError::InvalidInput(format!("unknown storage '{storage_id}'")))
}

fn check_free_space(
    dst_root: &Path,
    dst_storage_id: &str,
    required_bytes: u64,
    min_free_bytes: u64,
    available_bytes_override: Option<u64>,
) -> DbResult<()> {
    let needed = required_bytes.saturating_add(min_free_bytes);
    let avail_opt = match available_bytes_override {
        Some(v) => Some(v),
        None => available_disk_bytes(dst_root),
    };
    match avail_opt {
        Some(avail) => {
            if avail < needed {
                return Err(DbError::InvalidInput(format!(
                    "insufficient free space on destination storage '{dst_storage_id}': available {avail} bytes < required {needed} bytes (file {required_bytes} + reserve {min_free_bytes})"
                )));
            }
            Ok(())
        }
        None => {
            if min_free_bytes > 0 {
                return Err(DbError::InvalidInput(format!(
                    "refusing write to '{dst_storage_id}': unable to determine available disk space while min_free_bytes ({min_free_bytes}) is enforced"
                )));
            }
            Ok(())
        }
    }
}

fn load_source_file_meta(conn: &rusqlite::Connection, file_id: i64) -> DbResult<SourceFileMeta> {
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

fn stream_copy_to_tmp(src_path: &Path, tmp_path: &Path) -> DbResult<()> {
    let mut src_f = File::open(src_path)?;
    let mut tmp_f = File::create(tmp_path)?;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = src_f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        tmp_f.write_all(&buf[..n])?;
    }
    tmp_f.sync_all()?;
    Ok(())
}

/// Returns `true` if `a` and `b` both exist and refer to the exact same underlying physical file
/// (including NTFS hard links, case-only aliases, junctions, symlinks, and Unix `(dev, ino)`
/// hard links) using OS file identity comparison (`same_file::is_same_file`).
fn is_same_physical_file(a: &Path, b: &Path) -> DbResult<bool> {
    if !a.try_exists()? || !b.try_exists()? {
        return Ok(false);
    }
    Ok(same_file::is_same_file(a, b)?)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PublishOutcome {
    Published,
    AlreadyExists,
}

/// Atomically publish `tmp_path` to `dst_path` WITHOUT EVER overwriting an existing destination.
///
/// Prefers `fs::hard_link` (atomic & O(1) on NTFS/APFS/ext4/ZFS, fails with `AlreadyExists` if
/// `dst_path` exists). Falls back to `OpenOptions::create_new(true)` (`O_CREAT | O_EXCL` /
/// `CREATE_NEW`) only when `hard_link` is unsupported by the target filesystem.
fn publish_tmp_exclusively(tmp_path: &Path, dst_path: &Path) -> DbResult<PublishOutcome> {
    match fs::hard_link(tmp_path, dst_path) {
        Ok(()) => {
            let _ = fs::remove_file(tmp_path);
            Ok(PublishOutcome::Published)
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(tmp_path);
            Ok(PublishOutcome::AlreadyExists)
        }
        Err(_) => {
            // Fallback for filesystems without hard_link support (e.g., FAT32/exFAT/some SMB):
            // create_new(true) guarantees OS-level refusal if dst_path appeared concurrently.
            let mut dst_f = match OpenOptions::new().write(true).create_new(true).open(dst_path) {
                Ok(f) => f,
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    let _ = fs::remove_file(tmp_path);
                    return Ok(PublishOutcome::AlreadyExists);
                }
                Err(e) => {
                    let _ = fs::remove_file(tmp_path);
                    return Err(e.into());
                }
            };
            let copy_res = (|| -> std::io::Result<()> {
                let mut tmp_f = File::open(tmp_path)?;
                let mut buf = [0u8; 64 * 1024];
                loop {
                    let n = tmp_f.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    dst_f.write_all(&buf[..n])?;
                }
                dst_f.sync_all()?;
                Ok(())
            })();
            let _ = fs::remove_file(tmp_path);
            if let Err(e) = copy_res {
                let _ = fs::remove_file(dst_path);
                return Err(e.into());
            }
            Ok(PublishOutcome::Published)
        }
    }
}

/// Fail closed if the catalog already records a different `content_id` at `(dst_sk, dst_rel_path)`
/// (even if its physical file was deleted on disk).
fn check_dst_catalog_conflict(
    conn: &rusqlite::Connection,
    dst_sk: i64,
    dst_storage_id: &str,
    dst_rel_path: &str,
    expected_content_id: i64,
    exclude_file_id: Option<i64>,
) -> DbResult<()> {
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

/// Record a DB-commit error message on a `verified` journal entry WITHOUT transitioning it out of
/// `verified` or deleting its `journal_pending` reference, so recovery (`D10b`) and migration
/// gates (`D11b`) continue tracking the incomplete operation after source removal.
fn record_commit_error_preserving_verified_pending(
    conn: &rusqlite::Connection,
    journal_id: i64,
    actual_hash: Option<&str>,
    error_message: &str,
) {
    if let Ok(now) = now_utc_ns() {
        let _ = conn.execute(
            "UPDATE journal_history
             SET actual_hash = COALESCE(?1, actual_hash),
                 error_message = ?2,
                 updated_at = ?3
             WHERE id = ?4 AND state = 'verified'",
            params![actual_hash, error_message, now, journal_id],
        );
    }
}

type DualPathHook<'a> = &'a dyn Fn(&Path, &Path);
type VerifyFileHook<'a> = &'a dyn Fn(usize, &Path);

/// Optional test-only hooks for deterministic injection of mid-operation disconnects,
/// volume swaps, destination corruption, or TOCTOU races.
#[derive(Default)]
struct TransferTestHooks<'a> {
    after_planned: Option<DualPathHook<'a>>,
    after_copied_before_verify: Option<DualPathHook<'a>>,
    after_verify_before_publish: Option<DualPathHook<'a>>,
    after_verified_before_remove_src: Option<DualPathHook<'a>>,
    after_remove_src_before_db_commit: Option<DualPathHook<'a>>,
}

// ---------------------------------------------------------------------------
// V11Database: Backup, Verify, Move
// ---------------------------------------------------------------------------

impl V11Database {
    /// Re-verify live host mount & volume identity mid-operation and confirm neither the mounted
    /// `root_path` nor the expected `volume_id` changed since operation start.
    #[allow(clippy::too_many_arguments)]
    fn reverify_expected_mount_live(
        &self,
        storage_id: &str,
        host_id: &str,
        policy: V11StoragePolicy,
        identity_req: IdentityRequirement,
        sealed: bool,
        expected_root: &Path,
        expected_volume_id: Option<&str>,
    ) -> DbResult<()> {
        let assess = self.verify_live_for_operation(
            storage_id,
            host_id,
            policy,
            identity_req,
            sealed,
            false,
        )?;
        if assess.root_path.as_deref() != Some(expected_root) {
            return Err(DbError::InvalidInput(format!(
                "refusing operation: storage '{storage_id}' mount root changed mid-operation on host '{host_id}' (expected '{}', got {:?})",
                expected_root.display(),
                assess.root_path
            )));
        }
        if assess.storage.volume_id.as_deref() != expected_volume_id {
            return Err(DbError::InvalidInput(format!(
                "refusing operation: storage '{storage_id}' expected volume_id changed mid-operation (expected {:?}, got {:?})",
                expected_volume_id,
                assess.storage.volume_id
            )));
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // 1. Backup Candidates & Host-Verified Safe Backup
    // -----------------------------------------------------------------------

    /// Select present files whose `content_id` does not yet exist on `dst_storage_id` or its
    /// logical `dst_domain`, deduplicated per `content_id` preferring `hot > warm > archive > inbox > backup`.
    #[allow(clippy::too_many_arguments)]
    pub fn select_v11_backup_candidates(
        &self,
        dst_storage_id: &str,
        dst_domain: &str,
        src_storage_filter: Option<&str>,
        include_sidecars: bool,
        skip_exported: bool,
        limit: Option<usize>,
    ) -> DbResult<Vec<V11BackupCandidateRow>> {
        let dst_sk = resolve_storage_key(&self.conn, dst_storage_id)?;
        let src_sk_filter = match src_storage_filter {
            Some(sid) => Some(resolve_storage_key(&self.conn, sid)?),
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
            Ok(V11BackupCandidateRow {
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

    /// Safely copy a single cataloged file to a host-verified Managed Backup destination.
    ///
    /// - Enforces D3a live mount + volume identity verification on BOTH source (`ReadSource`) and
    ///   destination (`BackupWrite`) before starting and right before writing/verifying.
    /// - Refuses `read_only`, `external`, `sealed`, `retired`, offline, or mismatched volumes.
    /// - Enforces destination free-space requirement before creating directories or writing files.
    /// - Never overwrites differing content and never mutates or deletes the source file.
    /// - `dry_run = true` performs identical live checks with ZERO DB or filesystem writes.
    pub fn backup_file(&self, req: &V11BackupFileRequest<'_>) -> DbResult<V11BackupFileOutcome> {
        self.backup_file_inner(req, &TransferTestHooks::default())
    }

    fn backup_file_inner(
        &self,
        req: &V11BackupFileRequest<'_>,
        hooks: &TransferTestHooks<'_>,
    ) -> DbResult<V11BackupFileOutcome> {
        validate_safe_rel_path(req.dst_rel_path)?;
        let src = load_source_file_meta(&self.conn, req.file_id)?;

        if src.storage_id == req.dst_storage_id {
            return Err(DbError::InvalidInput(format!(
                "refusing self-backup on storage '{}'",
                src.storage_id
            )));
        }

        // 1. Live host-scoped authorization on BOTH source and destination BEFORE any disk/DB mutation.
        let src_assess = self.verify_live_for_operation(
            &src.storage_id,
            req.host_id,
            V11StoragePolicy::ReadSource,
            req.identity_req,
            false,
            req.dry_run,
        )?;
        let dst_assess = self.verify_live_for_operation(
            req.dst_storage_id,
            req.host_id,
            V11StoragePolicy::BackupWrite,
            req.identity_req,
            req.dst_sealed,
            req.dry_run,
        )?;
        let src_root = src_assess.root_path.ok_or_else(|| {
            DbError::InvalidInput(format!(
                "verified source storage '{}' has no mount root on host '{}'",
                src.storage_id, req.host_id
            ))
        })?;
        let dst_root = dst_assess.root_path.ok_or_else(|| {
            DbError::InvalidInput(format!(
                "verified destination storage '{}' has no mount root on host '{}'",
                req.dst_storage_id, req.host_id
            ))
        })?;
        let dst_sk = dst_assess.storage.storage_key;
        let dst_expected_vid = dst_assess.storage.volume_id.clone();

        // 2. Verify source file exists and matches cataloged size + hash.
        let src_path = src_root.join(&src.rel_path);
        if !src_path.try_exists()? {
            return Err(DbError::InvalidInput(format!(
                "source file missing on disk: '{}'",
                src_path.display()
            )));
        }
        let (actual_src_size, actual_src_hash) = hash_file_with_algo(&src_path, src.hash_algo)?;
        if actual_src_size != src.byte_size || actual_src_hash != src.hash_hex {
            return Err(DbError::InvalidInput(format!(
                "refusing backup of file #{}: source content on disk ({}:{}) differs from catalog ({}:{})",
                src.file_id, actual_src_size, actual_src_hash, src.byte_size, src.hash_hex
            )));
        }

        // 3. Check catalog destination conflict and destination existing path (never overwrite differing content).
        check_dst_catalog_conflict(
            &self.conn,
            dst_sk,
            req.dst_storage_id,
            req.dst_rel_path,
            src.content_id,
            None,
        )?;
        let dst_path = dst_root.join(req.dst_rel_path);
        if is_same_physical_file(&src_path, &dst_path)? {
            return Err(DbError::InvalidInput(format!(
                "refusing self-backup: source '{}' and destination '{}' refer to the same physical file",
                src_path.display(),
                dst_path.display()
            )));
        }
        let mut already_identical_on_disk = false;
        if dst_path.try_exists()? {
            let (dst_size, dst_hash) = hash_file_with_algo(&dst_path, src.hash_algo)?;
            if dst_size != src.byte_size || dst_hash != src.hash_hex {
                return Err(DbError::InvalidInput(format!(
                    "refusing to overwrite differing content at '{}' (src {}:{}, dst {}:{})",
                    dst_path.display(),
                    src.byte_size,
                    src.hash_hex,
                    dst_size,
                    dst_hash
                )));
            }
            already_identical_on_disk = true;
        }

        // 4. Enforce free-space requirement BEFORE mkdir/copy (also enforced in dry_run!).
        if !already_identical_on_disk {
            check_free_space(
                &dst_root,
                req.dst_storage_id,
                src.byte_size,
                req.min_free_bytes,
                req.available_bytes_override,
            )?;
        }

        if req.dry_run {
            return Ok(V11BackupFileOutcome {
                dry_run: true,
                already_present_identical: already_identical_on_disk,
                dst_file_id: None,
                journal_id: None,
                hash_algo: src.hash_algo,
                hash_hex: src.hash_hex,
                byte_size: src.byte_size,
            });
        }

        // 5. Record Journal Planned (`journal_history` + `journal_pending`).
        let journal_id = self.insert_journal_entry(&JournalEntryInput {
            op_group_id: req.op_group_id.to_string(),
            op_type: JournalOpType::Backup,
            state: JournalState::Planned,
            host_id: Some(req.host_id.to_string()),
            asset_id: src.asset_id,
            file_id: Some(src.file_id),
            src_storage_id: Some(src.storage_id.clone()),
            src_rel_path: Some(src.rel_path.clone()),
            dst_storage_id: Some(req.dst_storage_id.to_string()),
            dst_rel_path: Some(req.dst_rel_path.to_string()),
            expected_algo: Some(src.hash_algo.as_str().to_string()),
            expected_hash: Some(src.hash_hex.clone()),
            actual_hash: None,
            byte_size: Some(src.byte_size as i64),
            error_message: None,
        })?;

        if let Some(hook) = hooks.after_planned {
            hook(&src_root, &dst_root);
        }

        // 6. Re-verify live mounts right before copying, copy -> flush -> verify -> publish.
        let mut observed_actual_hash: Option<String> = None;
        let copy_res = (|| -> DbResult<()> {
            self.verify_live_for_operation(
                &src.storage_id,
                req.host_id,
                V11StoragePolicy::ReadSource,
                req.identity_req,
                false,
                false,
            )?;
            self.verify_live_for_operation(
                req.dst_storage_id,
                req.host_id,
                V11StoragePolicy::BackupWrite,
                req.identity_req,
                req.dst_sealed,
                false,
            )?;

            if let Some(parent) = dst_path.parent() {
                fs::create_dir_all(parent)?;
            }

            if !dst_path.try_exists()? {
                let tmp_name = format!(".wingpv-tmp-{}-{}", journal_id, Uuid::now_v7());
                let tmp_path = dst_path.parent().unwrap_or(&dst_root).join(tmp_name);
                if let Err(copy_err) = stream_copy_to_tmp(&src_path, &tmp_path) {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(copy_err);
                }

                self.update_journal_state(journal_id, JournalState::Copied, None, None)?;

                if let Some(hook) = hooks.after_copied_before_verify {
                    hook(&tmp_path, &dst_root);
                }

                // Re-verify destination mount is still online & identity-matched before verify/publish.
                if let Err(live_err) = self.verify_live_for_operation(
                    req.dst_storage_id,
                    req.host_id,
                    V11StoragePolicy::BackupWrite,
                    req.identity_req,
                    req.dst_sealed,
                    false,
                ) {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(live_err);
                }

                let (ver_size, ver_hash) = match hash_file_with_algo(&tmp_path, src.hash_algo) {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = fs::remove_file(&tmp_path);
                        return Err(e);
                    }
                };
                observed_actual_hash = Some(ver_hash.clone());
                if ver_size != src.byte_size || ver_hash != src.hash_hex {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(DbError::InvalidInput(format!(
                        "backup verification hash mismatch: expected {}:{}, got {}:{}",
                        src.byte_size, src.hash_hex, ver_size, ver_hash
                    )));
                }

                if let Some(hook) = hooks.after_verify_before_publish {
                    hook(&tmp_path, &dst_path);
                }

                // Re-verify destination mount & volume identity RIGHT BEFORE publish so a volume
                // swap after tmp hashing can NEVER publish onto or accept files from another disk!
                if let Err(live_err) = self.reverify_expected_mount_live(
                    req.dst_storage_id,
                    req.host_id,
                    V11StoragePolicy::BackupWrite,
                    req.identity_req,
                    req.dst_sealed,
                    &dst_root,
                    dst_expected_vid.as_deref(),
                ) {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(live_err);
                }

                // Publish atomically WITHOUT ever overwriting an existing destination.
                match publish_tmp_exclusively(&tmp_path, &dst_path)? {
                    PublishOutcome::Published => {}
                    PublishOutcome::AlreadyExists => {
                        if is_same_physical_file(&src_path, &dst_path)? {
                            return Err(DbError::InvalidInput(format!(
                                "refusing backup: concurrently appeared destination '{}' is the same physical file as source '{}'",
                                dst_path.display(),
                                src_path.display()
                            )));
                        }
                        let (dst_size, dst_hash) = hash_file_with_algo(&dst_path, src.hash_algo)?;
                        observed_actual_hash = Some(dst_hash.clone());
                        if dst_size != src.byte_size || dst_hash != src.hash_hex {
                            return Err(DbError::InvalidInput(format!(
                                "refusing to overwrite concurrently appeared differing content at '{}' (expected {}:{}, got {}:{})",
                                dst_path.display(),
                                src.byte_size,
                                src.hash_hex,
                                dst_size,
                                dst_hash
                            )));
                        }
                    }
                }

                // Always verify the final published destination file on disk (guards against
                // post-verify mutation before publish and non-hardlink fallback copy corruption)
                // and confirm it is an independent physical copy (never a hard link to source).
                if is_same_physical_file(&src_path, &dst_path)? {
                    return Err(DbError::InvalidInput(format!(
                        "refusing backup: published destination '{}' is the same physical file as source '{}'",
                        dst_path.display(),
                        src_path.display()
                    )));
                }
                let (final_dst_size, final_dst_hash) =
                    hash_file_with_algo(&dst_path, src.hash_algo)?;
                observed_actual_hash = Some(final_dst_hash.clone());
                if final_dst_size != src.byte_size || final_dst_hash != src.hash_hex {
                    return Err(DbError::InvalidInput(format!(
                        "backup final destination verification hash mismatch at '{}': expected {}:{}, got {}:{}",
                        dst_path.display(),
                        src.byte_size,
                        src.hash_hex,
                        final_dst_size,
                        final_dst_hash
                    )));
                }
                // Re-verify destination mount & volume identity RIGHT BEFORE transitioning to Verified.
                self.reverify_expected_mount_live(
                    req.dst_storage_id,
                    req.host_id,
                    V11StoragePolicy::BackupWrite,
                    req.identity_req,
                    req.dst_sealed,
                    &dst_root,
                    dst_expected_vid.as_deref(),
                )?;
                self.update_journal_state(
                    journal_id,
                    JournalState::Verified,
                    observed_actual_hash.as_deref(),
                    None,
                )?;
            } else {
                // Destination exists (or appeared concurrently after pre-check): MUST confirm it is
                // an independent physical file AND re-measure its actual content!
                if is_same_physical_file(&src_path, &dst_path)? {
                    return Err(DbError::InvalidInput(format!(
                        "refusing backup: destination '{}' is the same physical file as source '{}'",
                        dst_path.display(),
                        src_path.display()
                    )));
                }
                let (dst_size, dst_hash) = hash_file_with_algo(&dst_path, src.hash_algo)?;
                observed_actual_hash = Some(dst_hash.clone());
                if dst_size != src.byte_size || dst_hash != src.hash_hex {
                    return Err(DbError::InvalidInput(format!(
                        "refusing to overwrite differing content at '{}' (expected {}:{}, got {}:{})",
                        dst_path.display(),
                        src.byte_size,
                        src.hash_hex,
                        dst_size,
                        dst_hash
                    )));
                }
                // Re-verify destination mount & volume identity RIGHT BEFORE transitioning to Verified.
                self.reverify_expected_mount_live(
                    req.dst_storage_id,
                    req.host_id,
                    V11StoragePolicy::BackupWrite,
                    req.identity_req,
                    req.dst_sealed,
                    &dst_root,
                    dst_expected_vid.as_deref(),
                )?;
                self.update_journal_state(
                    journal_id,
                    JournalState::Verified,
                    Some(&dst_hash),
                    None,
                )?;
            }
            Ok(())
        })();

        if let Err(err) = copy_res {
            let _ = self.update_journal_state(
                journal_id,
                JournalState::Failed,
                observed_actual_hash.as_deref(),
                Some(&err.to_string()),
            );
            return Err(err);
        }

        // 7. Register backup copy in `files` and commit journal atomically.
        let now = now_utc_ns()?;
        let (file_name, file_stem, ext) = split_rel_path_parts(req.dst_rel_path);
        let commit_res = (|| -> DbResult<i64> {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            let existing_dst: Option<(i64, Option<i64>)> = tx
                .query_row(
                    "SELECT id, content_id FROM files WHERE storage_key = ?1 AND rel_path = ?2",
                    params![dst_sk, req.dst_rel_path],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;

            let dst_file_id = match existing_dst {
                Some((fid, Some(cid))) if cid == src.content_id => {
                    tx.execute(
                        "UPDATE files
                         SET asset_id = ?1,
                             role = 'backup',
                             presence = 'present',
                             byte_size = ?2,
                             mtime_ns = ?3,
                             ctime_ns = ?4,
                             updated_at = ?5,
                             last_seen_at = ?5,
                             last_verified_at = ?5
                         WHERE id = ?6",
                        params![
                            src.asset_id,
                            src.byte_size as i64,
                            src.mtime_ns,
                            src.ctime_ns,
                            now,
                            fid
                        ],
                    )?;
                    fid
                }
                Some((fid, other_cid)) => {
                    return Err(DbError::InvalidInput(format!(
                        "refusing backup DB commit: destination '{}:{}' (file #{fid}) already references differing content_id {:?}",
                        req.dst_storage_id, req.dst_rel_path, other_cid
                    )));
                }
                None => {
                    tx.execute(
                        "INSERT INTO files (
                            storage_key, rel_path, file_name, file_stem, ext,
                            byte_size, mtime_ns, ctime_ns, content_id, asset_id,
                            role, presence, created_at, updated_at, last_seen_at, last_verified_at
                         ) VALUES (
                            ?1, ?2, ?3, ?4, ?5,
                            ?6, ?7, ?8, ?9, ?10,
                            'backup', 'present', ?11, ?11, ?11, ?11
                         )",
                        params![
                            dst_sk,
                            req.dst_rel_path,
                            file_name,
                            file_stem,
                            ext,
                            src.byte_size as i64,
                            src.mtime_ns,
                            src.ctime_ns,
                            src.content_id,
                            src.asset_id,
                            now
                        ],
                    )?;
                    tx.last_insert_rowid()
                }
            };

            tx.execute(
                "UPDATE journal_history
                 SET state = 'committed',
                     actual_hash = COALESCE(?1, actual_hash),
                     updated_at = ?2
                 WHERE id = ?3",
                params![observed_actual_hash.as_deref(), now, journal_id],
            )?;
            tx.execute(
                "DELETE FROM journal_pending WHERE id = ?1",
                params![journal_id],
            )?;
            bump_v11_catalog_generation(&tx)?;
            tx.commit()?;
            Ok(dst_file_id)
        })();

        match commit_res {
            Ok(dst_file_id) => Ok(V11BackupFileOutcome {
                dry_run: false,
                already_present_identical: already_identical_on_disk,
                dst_file_id: Some(dst_file_id),
                journal_id: Some(journal_id),
                hash_algo: src.hash_algo,
                hash_hex: src.hash_hex,
                byte_size: src.byte_size,
            }),
            Err(err) => {
                let _ = self.update_journal_state(
                    journal_id,
                    JournalState::Failed,
                    observed_actual_hash.as_deref(),
                    Some(&err.to_string()),
                );
                Err(err)
            }
        }
    }

    // -----------------------------------------------------------------------
    // 2. Verify Candidates & Host-Verified Integrity Verification
    // -----------------------------------------------------------------------

    /// Select present files with recorded hashes on `storage_id` for integrity verification,
    /// prioritized by never-verified first, then oldest `last_verified_at` (UTC ns).
    pub fn select_v11_verify_candidates(
        &self,
        storage_id: &str,
        path_prefix: Option<&str>,
        older_than_ns: Option<i64>,
        limit: Option<usize>,
    ) -> DbResult<Vec<V11VerifyCandidateRow>> {
        let sk = resolve_storage_key(&self.conn, storage_id)?;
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
            Ok(V11VerifyCandidateRow {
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

    /// Verify file integrity on a host-verified storage (`ReadSource` policy).
    ///
    /// - Rejects offline, unmounted, or volume-mismatched storages Fail Closed without marking any
    ///   file `missing` or `corrupted`.
    /// - Re-verifies the live mount right before checking each file (and immediately if a file
    ///   appears missing or unreadable) so a mid-run disconnect or drive swap aborts safely
    ///   without falsely marking files `missing` / `corrupted`.
    /// - `dry_run = true` performs ZERO DB mutations (including `mount_probe` and `files`).
    pub fn verify_storage_files(
        &self,
        req: &V11VerifyStorageRequest<'_>,
    ) -> DbResult<V11VerifyReport> {
        self.verify_storage_files_inner(req, None)
    }

    fn verify_storage_files_inner(
        &self,
        req: &V11VerifyStorageRequest<'_>,
        before_file_hook: Option<VerifyFileHook<'_>>,
    ) -> DbResult<V11VerifyReport> {
        // 1. Live host-scoped authorization BEFORE reading or mutating anything.
        let assess = self.verify_live_for_operation(
            req.storage_id,
            req.host_id,
            V11StoragePolicy::ReadSource,
            req.identity_req,
            false,
            req.dry_run,
        )?;
        let root = assess.root_path.ok_or_else(|| {
            DbError::InvalidInput(format!(
                "verified storage '{}' has no mount root on host '{}'",
                req.storage_id, req.host_id
            ))
        })?;

        let candidates = self.select_v11_verify_candidates(
            req.storage_id,
            req.path_prefix,
            req.older_than_ns,
            req.limit,
        )?;

        let mut report = V11VerifyReport {
            dry_run: req.dry_run,
            checked: 0,
            verified_ok: 0,
            missing: 0,
            corrupted: 0,
            anomalies: Vec::new(),
        };
        let mut ok_ids: Vec<i64> = Vec::new();
        let mut missing_ids: Vec<i64> = Vec::new();
        let mut corrupted_ids: Vec<i64> = Vec::new();

        for (idx, item) in candidates.iter().enumerate() {
            if let Some(hook) = before_file_hook {
                hook(idx, &root);
            }

            // Re-verify live mount right before checking each file so mid-run disconnects /
            // volume swaps NEVER produce false `missing` or `corrupted` marks!
            self.verify_live_for_operation(
                req.storage_id,
                req.host_id,
                V11StoragePolicy::ReadSource,
                req.identity_req,
                false,
                req.dry_run,
            )?;

            let full_path = root.join(&item.rel_path);
            let exists = match full_path.try_exists() {
                Ok(v) => v,
                Err(io_err) => {
                    // Re-check mount health: if disconnected, return Fail-Closed disconnect error.
                    self.verify_live_for_operation(
                        req.storage_id,
                        req.host_id,
                        V11StoragePolicy::ReadSource,
                        req.identity_req,
                        false,
                        req.dry_run,
                    )?;
                    return Err(io_err.into());
                }
            };

            if !exists {
                // Double-check storage is STILL online & identity-matched before classifying `missing`.
                self.verify_live_for_operation(
                    req.storage_id,
                    req.host_id,
                    V11StoragePolicy::ReadSource,
                    req.identity_req,
                    false,
                    req.dry_run,
                )?;
                report.checked += 1;
                report.missing += 1;
                missing_ids.push(item.file_id);
                report.anomalies.push(V11VerifyAnomaly {
                    file_id: item.file_id,
                    rel_path: item.rel_path.clone(),
                    kind: "missing".to_string(),
                    expected_hash: item.expected_hash.clone(),
                    actual_hash: None,
                    expected_size: item.byte_size,
                    actual_size: None,
                });
                continue;
            }

            let (actual_size, actual_hash) = match hash_file_with_algo(&full_path, item.hash_algo) {
                Ok(v) => v,
                Err(hash_err) => {
                    // Re-check mount health so an I/O failure from a mid-run disconnect aborts
                    // cleanly instead of falsely marking `corrupted`.
                    self.verify_live_for_operation(
                        req.storage_id,
                        req.host_id,
                        V11StoragePolicy::ReadSource,
                        req.identity_req,
                        false,
                        req.dry_run,
                    )?;
                    return Err(hash_err);
                }
            };

            report.checked += 1;
            if actual_size == item.byte_size && actual_hash == item.expected_hash {
                report.verified_ok += 1;
                ok_ids.push(item.file_id);
            } else {
                // Re-check storage identity before classifying `corrupted` (e.g., drive swapped mid-read).
                self.verify_live_for_operation(
                    req.storage_id,
                    req.host_id,
                    V11StoragePolicy::ReadSource,
                    req.identity_req,
                    false,
                    req.dry_run,
                )?;
                report.corrupted += 1;
                corrupted_ids.push(item.file_id);
                report.anomalies.push(V11VerifyAnomaly {
                    file_id: item.file_id,
                    rel_path: item.rel_path.clone(),
                    kind: "corrupted".to_string(),
                    expected_hash: item.expected_hash.clone(),
                    actual_hash: Some(actual_hash),
                    expected_size: item.byte_size,
                    actual_size: Some(actual_size),
                });
            }
        }

        if !req.dry_run
            && (!ok_ids.is_empty()
                || (req.mark_anomalies && (!missing_ids.is_empty() || !corrupted_ids.is_empty())))
        {
            let now = now_utc_ns()?;
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            if !ok_ids.is_empty() {
                let mut stmt = tx.prepare_cached(
                    "UPDATE files
                     SET last_verified_at = ?1, last_seen_at = ?1, updated_at = ?1
                     WHERE id = ?2 AND presence = 'present'",
                )?;
                for fid in &ok_ids {
                    stmt.execute(params![now, fid])?;
                }
            }
            let mut mutated_presence = false;
            if req.mark_anomalies {
                if !missing_ids.is_empty() {
                    let mut stmt = tx.prepare_cached(
                        "UPDATE files SET presence = 'missing', updated_at = ?1 WHERE id = ?2",
                    )?;
                    for fid in &missing_ids {
                        mutated_presence |= stmt.execute(params![now, fid])? > 0;
                    }
                }
                if !corrupted_ids.is_empty() {
                    let mut stmt = tx.prepare_cached(
                        "UPDATE files SET presence = 'corrupted', updated_at = ?1 WHERE id = ?2",
                    )?;
                    for fid in &corrupted_ids {
                        mutated_presence |= stmt.execute(params![now, fid])? > 0;
                    }
                }
            }
            if mutated_presence {
                bump_v11_catalog_generation(&tx)?;
            }
            tx.commit()?;
        }

        Ok(report)
    }

    // -----------------------------------------------------------------------
    // 3. Host-Verified Safe Tier Move (Preserves Asset ID & Originals)
    // -----------------------------------------------------------------------

    /// Safely move a single cataloged file between writable Hot/Warm/Archive storages (`TierMove`).
    ///
    /// - Enforces D3a live mount + volume identity verification on BOTH source and destination
    ///   (`V11StoragePolicy::TierMove`) before starting, right before copying, after copying, and
    ///   right before removing the source file.
    /// - Refuses `read_only`, `external`, `backup`, `inbox`, `quarantine`, `retired`, offline, or
    ///   mismatched volumes.
    /// - Enforces destination free-space requirement (`file_size + min_free_bytes`).
    /// - Never deletes the source file unless the destination is written, flushed, hash-verified,
    ///   and journaled (`Verified`), and both mounts remain online & verified.
    /// - Preserves `Asset ID`, `public_id`, `content_id`, ratings, and tags.
    /// - `dry_run = true` performs identical live checks with ZERO DB or filesystem writes.
    pub fn move_file(&self, req: &V11MoveFileRequest<'_>) -> DbResult<V11MoveFileOutcome> {
        self.move_file_inner(req, &TransferTestHooks::default())
    }

    fn move_file_inner(
        &self,
        req: &V11MoveFileRequest<'_>,
        hooks: &TransferTestHooks<'_>,
    ) -> DbResult<V11MoveFileOutcome> {
        validate_safe_rel_path(req.dst_rel_path)?;
        let src = load_source_file_meta(&self.conn, req.file_id)?;

        if src.storage_id == req.dst_storage_id
            && src.rel_path.eq_ignore_ascii_case(req.dst_rel_path)
        {
            return Err(DbError::InvalidInput(format!(
                "refusing self-move to identical/case-aliased location '{}:{}' -> '{}:{}'",
                src.storage_id, src.rel_path, req.dst_storage_id, req.dst_rel_path
            )));
        }

        // Refuse moving a file referenced by an active pending journal operation.
        let pending_refs: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM journal_pending WHERE file_id = ?1",
            params![src.file_id],
            |r| r.get(0),
        )?;
        if pending_refs > 0 {
            return Err(DbError::InvalidInput(format!(
                "refusing move of file #{}: {pending_refs} pending journal operation(s) reference it",
                src.file_id
            )));
        }

        // 1. Live host-scoped TierMove authorization on BOTH source and destination.
        let src_assess = self.verify_live_for_operation(
            &src.storage_id,
            req.host_id,
            V11StoragePolicy::TierMove,
            req.identity_req,
            false,
            req.dry_run,
        )?;
        let dst_assess = self.verify_live_for_operation(
            req.dst_storage_id,
            req.host_id,
            V11StoragePolicy::TierMove,
            req.identity_req,
            false,
            req.dry_run,
        )?;
        let src_root = src_assess.root_path.ok_or_else(|| {
            DbError::InvalidInput(format!(
                "verified source storage '{}' has no mount root on host '{}'",
                src.storage_id, req.host_id
            ))
        })?;
        let dst_root = dst_assess.root_path.ok_or_else(|| {
            DbError::InvalidInput(format!(
                "verified destination storage '{}' has no mount root on host '{}'",
                req.dst_storage_id, req.host_id
            ))
        })?;
        let dst_sk = dst_assess.storage.storage_key;
        let dst_expected_vid = dst_assess.storage.volume_id.clone();

        // 2. Verify source file exists and matches cataloged size + hash (reject external edit).
        let src_path = src_root.join(&src.rel_path);
        if !src_path.try_exists()? {
            return Err(DbError::InvalidInput(format!(
                "source file missing on disk: '{}'",
                src_path.display()
            )));
        }
        let (actual_src_size, actual_src_hash) = hash_file_with_algo(&src_path, src.hash_algo)?;
        if actual_src_size != src.byte_size || actual_src_hash != src.hash_hex {
            return Err(DbError::InvalidInput(format!(
                "refusing move of file #{}: source content on disk ({}:{}) differs from catalog ({}:{})",
                src.file_id, actual_src_size, actual_src_hash, src.byte_size, src.hash_hex
            )));
        }

        // 3. Check catalog destination conflict, same-physical-file aliasing, and existing path.
        check_dst_catalog_conflict(
            &self.conn,
            dst_sk,
            req.dst_storage_id,
            req.dst_rel_path,
            src.content_id,
            Some(src.file_id),
        )?;
        let dst_path = dst_root.join(req.dst_rel_path);
        if is_same_physical_file(&src_path, &dst_path)? {
            return Err(DbError::InvalidInput(format!(
                "refusing self-move: source '{}' and destination '{}' refer to the same physical file",
                src_path.display(),
                dst_path.display()
            )));
        }
        let mut dst_already_identical = false;
        if dst_path.try_exists()? {
            let (dst_size, dst_hash) = hash_file_with_algo(&dst_path, src.hash_algo)?;
            if dst_size != src.byte_size || dst_hash != src.hash_hex {
                return Err(DbError::InvalidInput(format!(
                    "refusing to overwrite differing content at '{}' (src {}:{}, dst {}:{})",
                    dst_path.display(),
                    src.byte_size,
                    src.hash_hex,
                    dst_size,
                    dst_hash
                )));
            }
            dst_already_identical = true;
        }

        // 4. Enforce free-space requirement BEFORE mkdir/copy (also enforced in dry_run!).
        if !dst_already_identical {
            check_free_space(
                &dst_root,
                req.dst_storage_id,
                src.byte_size,
                req.min_free_bytes,
                req.available_bytes_override,
            )?;
        }

        if req.dry_run {
            return Ok(V11MoveFileOutcome {
                dry_run: true,
                asset_id: src.asset_id,
                resulting_file_id: src.file_id,
                journal_id: None,
                hash_algo: src.hash_algo,
                hash_hex: src.hash_hex,
                byte_size: src.byte_size,
            });
        }

        // 5. Record Journal Planned (`journal_history` + `journal_pending`).
        let journal_id = self.insert_journal_entry(&JournalEntryInput {
            op_group_id: req.op_group_id.to_string(),
            op_type: JournalOpType::Move,
            state: JournalState::Planned,
            host_id: Some(req.host_id.to_string()),
            asset_id: src.asset_id,
            file_id: Some(src.file_id),
            src_storage_id: Some(src.storage_id.clone()),
            src_rel_path: Some(src.rel_path.clone()),
            dst_storage_id: Some(req.dst_storage_id.to_string()),
            dst_rel_path: Some(req.dst_rel_path.to_string()),
            expected_algo: Some(src.hash_algo.as_str().to_string()),
            expected_hash: Some(src.hash_hex.clone()),
            actual_hash: None,
            byte_size: Some(src.byte_size as i64),
            error_message: None,
        })?;

        if let Some(hook) = hooks.after_planned {
            hook(&src_root, &dst_root);
        }

        // 6. Re-verify live mounts right before copying, copy -> flush -> verify -> publish.
        let mut observed_actual_hash: Option<String> = None;
        let copy_and_verify_res = (|| -> DbResult<()> {
            self.verify_live_for_operation(
                &src.storage_id,
                req.host_id,
                V11StoragePolicy::TierMove,
                req.identity_req,
                false,
                false,
            )?;
            self.verify_live_for_operation(
                req.dst_storage_id,
                req.host_id,
                V11StoragePolicy::TierMove,
                req.identity_req,
                false,
                false,
            )?;

            if let Some(parent) = dst_path.parent() {
                fs::create_dir_all(parent)?;
            }

            if !dst_path.try_exists()? {
                let tmp_name = format!(".wingpv-tmp-{}-{}", journal_id, Uuid::now_v7());
                let tmp_path = dst_path.parent().unwrap_or(&dst_root).join(tmp_name);
                if let Err(copy_err) = stream_copy_to_tmp(&src_path, &tmp_path) {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(copy_err);
                }

                self.update_journal_state(journal_id, JournalState::Copied, None, None)?;

                if let Some(hook) = hooks.after_copied_before_verify {
                    hook(&tmp_path, &dst_root);
                }

                // Re-verify destination mount before verifying/publishing.
                if let Err(live_err) = self.verify_live_for_operation(
                    req.dst_storage_id,
                    req.host_id,
                    V11StoragePolicy::TierMove,
                    req.identity_req,
                    false,
                    false,
                ) {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(live_err);
                }

                let (ver_size, ver_hash) = match hash_file_with_algo(&tmp_path, src.hash_algo) {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = fs::remove_file(&tmp_path);
                        return Err(e);
                    }
                };
                observed_actual_hash = Some(ver_hash.clone());
                if ver_size != src.byte_size || ver_hash != src.hash_hex {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(DbError::InvalidInput(format!(
                        "move verification hash mismatch (source preserved): expected {}:{}, got {}:{}",
                        src.byte_size, src.hash_hex, ver_size, ver_hash
                    )));
                }

                if let Some(hook) = hooks.after_verify_before_publish {
                    hook(&tmp_path, &dst_path);
                }

                // Re-verify destination mount & volume identity RIGHT BEFORE publish!
                if let Err(live_err) = self.reverify_expected_mount_live(
                    req.dst_storage_id,
                    req.host_id,
                    V11StoragePolicy::TierMove,
                    req.identity_req,
                    false,
                    &dst_root,
                    dst_expected_vid.as_deref(),
                ) {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(live_err);
                }

                // Publish atomically WITHOUT ever overwriting an existing destination.
                match publish_tmp_exclusively(&tmp_path, &dst_path)? {
                    PublishOutcome::Published => {}
                    PublishOutcome::AlreadyExists => {
                        if is_same_physical_file(&src_path, &dst_path)? {
                            return Err(DbError::InvalidInput(format!(
                                "refusing move: concurrently appeared destination '{}' is the same physical file as source '{}'",
                                dst_path.display(),
                                src_path.display()
                            )));
                        }
                        let (dst_size, dst_hash) = hash_file_with_algo(&dst_path, src.hash_algo)?;
                        observed_actual_hash = Some(dst_hash.clone());
                        if dst_size != src.byte_size || dst_hash != src.hash_hex {
                            return Err(DbError::InvalidInput(format!(
                                "refusing to overwrite concurrently appeared differing content at '{}' (source preserved): expected {}:{}, got {}:{}",
                                dst_path.display(),
                                src.byte_size,
                                src.hash_hex,
                                dst_size,
                                dst_hash
                            )));
                        }
                    }
                }
                if is_same_physical_file(&src_path, &dst_path)? {
                    return Err(DbError::InvalidInput(format!(
                        "refusing move: published destination '{}' is the same physical file as source '{}'",
                        dst_path.display(),
                        src_path.display()
                    )));
                }
                let (pub_dst_size, pub_dst_hash) =
                    hash_file_with_algo(&dst_path, src.hash_algo)?;
                observed_actual_hash = Some(pub_dst_hash.clone());
                if pub_dst_size != src.byte_size || pub_dst_hash != src.hash_hex {
                    return Err(DbError::InvalidInput(format!(
                        "move published destination verification hash mismatch (source preserved): expected {}:{}, got {}:{}",
                        src.byte_size, src.hash_hex, pub_dst_size, pub_dst_hash
                    )));
                }
            } else {
                if is_same_physical_file(&src_path, &dst_path)? {
                    return Err(DbError::InvalidInput(format!(
                        "refusing move: destination '{}' is the same physical file as source '{}'",
                        dst_path.display(),
                        src_path.display()
                    )));
                }
                let (dst_size, dst_hash) = hash_file_with_algo(&dst_path, src.hash_algo)?;
                observed_actual_hash = Some(dst_hash.clone());
                if dst_size != src.byte_size || dst_hash != src.hash_hex {
                    return Err(DbError::InvalidInput(format!(
                        "refusing to overwrite differing content at '{}' (source preserved): expected {}:{}, got {}:{}",
                        dst_path.display(),
                        src.byte_size,
                        src.hash_hex,
                        dst_size,
                        dst_hash
                    )));
                }
            }

            // Re-verify destination mount & volume identity RIGHT BEFORE transitioning to Verified!
            self.reverify_expected_mount_live(
                req.dst_storage_id,
                req.host_id,
                V11StoragePolicy::TierMove,
                req.identity_req,
                false,
                &dst_root,
                dst_expected_vid.as_deref(),
            )?;

            self.update_journal_state(
                journal_id,
                JournalState::Verified,
                observed_actual_hash.as_deref(),
                None,
            )?;

            if let Some(hook) = hooks.after_verified_before_remove_src {
                hook(&src_root, &dst_root);
            }

            // 7. Re-verify BOTH mounts, DB conflict, distinct physical files, and source/destination
            //    integrity right before removing source!
            self.verify_live_for_operation(
                req.dst_storage_id,
                req.host_id,
                V11StoragePolicy::TierMove,
                req.identity_req,
                false,
                false,
            )?;
            self.verify_live_for_operation(
                &src.storage_id,
                req.host_id,
                V11StoragePolicy::TierMove,
                req.identity_req,
                false,
                false,
            )?;
            if is_same_physical_file(&src_path, &dst_path)? {
                return Err(DbError::InvalidInput(format!(
                    "refusing source removal: source '{}' and destination '{}' refer to the same physical file",
                    src_path.display(),
                    dst_path.display()
                )));
            }
            check_dst_catalog_conflict(
                &self.conn,
                dst_sk,
                req.dst_storage_id,
                req.dst_rel_path,
                src.content_id,
                Some(src.file_id),
            )?;
            let (final_dst_size, final_dst_hash) = hash_file_with_algo(&dst_path, src.hash_algo)?;
            observed_actual_hash = Some(final_dst_hash.clone());
            if final_dst_size != src.byte_size || final_dst_hash != src.hash_hex {
                return Err(DbError::InvalidInput(format!(
                    "refusing source removal: destination verification failed right before removal (expected {}:{}, got {}:{})",
                    src.byte_size, src.hash_hex, final_dst_size, final_dst_hash
                )));
            }
            let (final_src_size, final_src_hash) = hash_file_with_algo(&src_path, src.hash_algo)?;
            if final_src_size != src.byte_size || final_src_hash != src.hash_hex {
                return Err(DbError::InvalidInput(format!(
                    "refusing source removal: source file was modified externally during move (expected {}:{}, got {}:{})",
                    src.byte_size, src.hash_hex, final_src_size, final_src_hash
                )));
            }

            // Destination is written, flushed, verified, and journaled (`Verified`) — now safe to remove source.
            fs::remove_file(&src_path)?;
            Ok(())
        })();

        if let Err(err) = copy_and_verify_res {
            let _ = self.update_journal_state(
                journal_id,
                JournalState::Failed,
                observed_actual_hash.as_deref(),
                Some(&err.to_string()),
            );
            return Err(err);
        }

        if let Some(hook) = hooks.after_remove_src_before_db_commit {
            hook(&src_root, &dst_root);
        }

        // 8. Atomically update `files` (preserving `asset_id` / `content_id`) and commit journal.
        let now = now_utc_ns()?;
        let (file_name, file_stem, ext) = split_rel_path_parts(req.dst_rel_path);
        let commit_res = (|| -> DbResult<i64> {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;

            // Remove journal_pending first in the same tx so if we delete the old `files` row
            // (when destination already had a catalog row for the same content), FK is satisfied.
            tx.execute(
                "UPDATE journal_history
                 SET state = 'committed',
                     actual_hash = COALESCE(?1, actual_hash),
                     updated_at = ?2
                 WHERE id = ?3",
                params![observed_actual_hash.as_deref(), now, journal_id],
            )?;
            tx.execute(
                "DELETE FROM journal_pending WHERE id = ?1",
                params![journal_id],
            )?;

            let existing_dst: Option<(i64, Option<i64>)> = tx
                .query_row(
                    "SELECT id, content_id FROM files
                     WHERE storage_key = ?1 AND rel_path = ?2 AND id != ?3",
                    params![dst_sk, req.dst_rel_path, src.file_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;

            let resulting_file_id = match existing_dst {
                Some((dst_fid, Some(cid))) if cid == src.content_id => {
                    tx.execute(
                        "UPDATE files
                         SET asset_id = ?1,
                             presence = 'present',
                             updated_at = ?2,
                             last_seen_at = ?2,
                             last_verified_at = ?2
                         WHERE id = ?3",
                        params![src.asset_id, now, dst_fid],
                    )?;
                    tx.execute("DELETE FROM files WHERE id = ?1", params![src.file_id])?;
                    dst_fid
                }
                Some((dst_fid, other_cid)) => {
                    return Err(DbError::InvalidInput(format!(
                        "refusing move DB commit: destination '{}:{}' (file #{dst_fid}) references differing content_id {:?}",
                        req.dst_storage_id, req.dst_rel_path, other_cid
                    )));
                }
                None => {
                    tx.execute(
                        "UPDATE files
                         SET storage_key = ?1,
                             rel_path = ?2,
                             file_name = ?3,
                             file_stem = ?4,
                             ext = ?5,
                             presence = 'present',
                             updated_at = ?6,
                             last_seen_at = ?6,
                             last_verified_at = ?6
                         WHERE id = ?7",
                        params![
                            dst_sk,
                            req.dst_rel_path,
                            file_name,
                            file_stem,
                            ext,
                            now,
                            src.file_id
                        ],
                    )?;
                    src.file_id
                }
            };

            bump_v11_catalog_generation(&tx)?;
            tx.commit()?;
            Ok(resulting_file_id)
        })();

        match commit_res {
            Ok(resulting_file_id) => Ok(V11MoveFileOutcome {
                dry_run: false,
                asset_id: src.asset_id,
                resulting_file_id,
                journal_id: Some(journal_id),
                hash_algo: src.hash_algo,
                hash_hex: src.hash_hex,
                byte_size: src.byte_size,
            }),
            Err(err) => {
                // Source has ALREADY been removed after verified copy; MUST keep journal in
                // `verified` state with its live `journal_pending` reference intact so D10b
                // recovery and D11b migration gates continue tracking this incomplete move!
                record_commit_error_preserving_verified_pending(
                    &self.conn,
                    journal_id,
                    observed_actual_hash.as_deref(),
                    &err.to_string(),
                );
                Err(err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::path::PathBuf;
    use tempfile::tempdir;
    use wing_photovault_core::config::StorageConfig;
    use wing_photovault_core::model::{AccessMode, BackupMode, FileRole, MediaType, StorageTier};
    use wing_photovault_core::volume::VOLUME_ID_FILENAME;
    use crate::repo::UpsertFileInput;

    fn write_volume_id_marker(root: &Path, volume_id: &str) -> std::io::Result<()> {
        fs::write(root.join(VOLUME_ID_FILENAME), format!("{volume_id}\n"))
    }

    fn mk_storage(
        id: &str,
        root: PathBuf,
        tier: StorageTier,
        access_mode: AccessMode,
        backup_mode: BackupMode,
        volume_id: Option<&str>,
    ) -> StorageConfig {
        StorageConfig {
            id: id.to_string(),
            root,
            media: MediaType::Nvme,
            tier,
            access_mode,
            backup_mode,
            failure_domain: Some(format!("dom-{id}")),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: volume_id.map(str::to_string),
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn seed_storage_with_marker(
        db: &V11Database,
        host_id: &str,
        id: &str,
        root: &Path,
        tier: StorageTier,
        access_mode: AccessMode,
        backup_mode: BackupMode,
        volume_id: &str,
    ) -> i64 {
        fs::create_dir_all(root).unwrap();
        write_volume_id_marker(root, volume_id).unwrap();
        let cfg = mk_storage(
            id,
            root.to_path_buf(),
            tier,
            access_mode,
            backup_mode,
            Some(volume_id),
        );
        let sk = db.upsert_storage_config(&cfg, false).unwrap();
        db.upsert_storage_mount(id, host_id, root).unwrap();
        sk
    }

    fn seed_file_on_disk_and_db(
        db: &V11Database,
        storage_id: &str,
        root: &Path,
        rel_path: &str,
        bytes: &[u8],
    ) -> (i64, i64, String) {
        let full = root.join(rel_path);
        if let Some(p) = full.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(&full, bytes).unwrap();
        let (size, hash) = hash_file_with_algo(&full, HashAlgorithm::Blake3).unwrap();
        let (file_name, file_stem, ext) = split_rel_path_parts(rel_path);
        let run_id = db.start_scan_run(storage_id, "full").unwrap();
        db.upsert_scanned_batch(
            &[UpsertFileInput {
                storage_id: storage_id.to_string(),
                rel_path: rel_path.to_string(),
                file_name,
                file_stem,
                ext,
                byte_size: size,
                mtime_ns: 1_700_000_000_000_000_000,
                ctime_ns: None,
                media_kind: MediaKind::Image,
                format: "jpg".to_string(),
                role: FileRole::Original,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: hash.clone(),
                partial_hash: None,
                metadata: None,
            }],
            run_id,
        )
        .unwrap();
        let (file_id, asset_id): (i64, i64) = db
            .conn
            .query_row(
                "SELECT f.id, f.asset_id FROM files f
                 JOIN storage_config s ON s.storage_key = f.storage_key
                 WHERE s.id = ?1 AND f.rel_path = ?2",
                params![storage_id, rel_path],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        (file_id, asset_id, hash)
    }

    #[test]
    fn d8_backup_normal_dry_run_offline_mismatch_low_space_and_readonly_protection() {
        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let bak_root = dir.path().join("bak_managed");
        let ro_root = dir.path().join("bak_readonly");
        let off_root = dir.path().join("bak_offline");

        let db = V11Database::create_in_memory().unwrap();
        db.upsert_host("pc-1", "Main PC", "windows").unwrap();

        seed_storage_with_marker(
            &db,
            "pc-1",
            "hot_1",
            &hot_root,
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            "vol-hot-1",
        );
        seed_storage_with_marker(
            &db,
            "pc-1",
            "bak_1",
            &bak_root,
            StorageTier::Backup,
            AccessMode::Managed,
            BackupMode::Managed,
            "vol-bak-1",
        );
        seed_storage_with_marker(
            &db,
            "pc-1",
            "bak_ro",
            &ro_root,
            StorageTier::Backup,
            AccessMode::ReadOnly,
            BackupMode::External,
            "vol-bak-ro",
        );
        // Offline backup (mount path does NOT exist on disk)
        let off_cfg = mk_storage(
            "bak_off",
            off_root.clone(),
            StorageTier::Backup,
            AccessMode::Managed,
            BackupMode::Managed,
            Some("vol-bak-off"),
        );
        db.upsert_storage_config(&off_cfg, false).unwrap();
        db.upsert_storage_mount("bak_off", "pc-1", &off_root).unwrap();

        let (fid, aid, hash) =
            seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/IMG_001.JPG", b"photo-bytes-001");

        // Candidate selection finds the unbacked file.
        let cands = db
            .select_v11_backup_candidates("bak_1", "dom-bak_1", None, false, false, None)
            .unwrap();
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].file_id, fid);

        // 1. Offline destination -> Fail Closed!
        assert!(db
            .backup_file(&V11BackupFileRequest {
                op_group_id: "bak-off",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "bak_off",
                dst_rel_path: "2026/IMG_001.JPG",
                dst_sealed: false,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .is_err());

        // 2. Read-only / external backup destination -> Fail Closed!
        assert!(db
            .backup_file(&V11BackupFileRequest {
                op_group_id: "bak-ro",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "bak_ro",
                dst_rel_path: "2026/IMG_001.JPG",
                dst_sealed: false,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .is_err());
        assert!(!ro_root.join("2026/IMG_001.JPG").exists());

        // 3. Sealed backup destination -> Fail Closed!
        assert!(db
            .backup_file(&V11BackupFileRequest {
                op_group_id: "bak-sealed",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "bak_1",
                dst_rel_path: "2026/IMG_001.JPG",
                dst_sealed: true,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .is_err());

        // 4. Insufficient free space (both dry_run and real) -> Fail Closed BEFORE mkdir!
        for dry in [true, false] {
            let err = db
                .backup_file(&V11BackupFileRequest {
                    op_group_id: "bak-nospace",
                    host_id: "pc-1",
                    file_id: fid,
                    dst_storage_id: "bak_1",
                    dst_rel_path: "2026/IMG_001.JPG",
                    dst_sealed: false,
                    min_free_bytes: 100,
                    available_bytes_override: Some(50),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: dry,
                })
                .unwrap_err()
                .to_string();
            assert!(err.contains("insufficient free space"), "got: {err}");
        }
        assert!(!bak_root.join("2026").exists());

        // 5. Volume mismatch (wrong disk connected) -> Fail Closed!
        write_volume_id_marker(&bak_root, "vol-WRONG-DISK").unwrap();
        assert!(db
            .backup_file(&V11BackupFileRequest {
                op_group_id: "bak-mismatch",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "bak_1",
                dst_rel_path: "2026/IMG_001.JPG",
                dst_sealed: false,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .is_err());
        assert!(!bak_root.join("2026").exists());
        // Restore correct volume marker.
        write_volume_id_marker(&bak_root, "vol-bak-1").unwrap();

        // 6. dry_run = true -> succeeds with ZERO DB and ZERO disk mutations!
        let gen_before = db.catalog_generation().unwrap();
        let probe_count_before: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM mount_probe", [], |r| r.get(0))
            .unwrap();
        let dry = db
            .backup_file(&V11BackupFileRequest {
                op_group_id: "bak-dry",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "bak_1",
                dst_rel_path: "2026/IMG_001.JPG",
                dst_sealed: false,
                min_free_bytes: 100,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: true,
            })
            .unwrap();
        assert!(dry.dry_run);
        assert!(!bak_root.join("2026/IMG_001.JPG").exists());
        assert_eq!(db.catalog_generation().unwrap(), gen_before);
        let probe_count_after: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM mount_probe", [], |r| r.get(0))
            .unwrap();
        assert_eq!(probe_count_before, probe_count_after);
        assert_eq!(db.count_pending_journal().unwrap(), 0);

        // 7. Real backup succeeds, copies + verifies + journals + preserves source & Asset ID!
        let real = db
            .backup_file(&V11BackupFileRequest {
                op_group_id: "bak-real",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "bak_1",
                dst_rel_path: "2026/IMG_001.JPG",
                dst_sealed: false,
                min_free_bytes: 100,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap();
        assert!(!real.dry_run);
        assert_eq!(real.hash_hex, hash);
        assert!(hot_root.join("2026/IMG_001.JPG").exists());
        assert_eq!(
            fs::read(bak_root.join("2026/IMG_001.JPG")).unwrap(),
            b"photo-bytes-001"
        );
        assert_eq!(db.count_pending_journal().unwrap(), 0);
        assert!(db.verify_journal_pending_consistency().unwrap().is_consistent());
        let dst_aid: i64 = db
            .conn
            .query_row(
                "SELECT asset_id FROM files WHERE id = ?1",
                params![real.dst_file_id.unwrap()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(dst_aid, aid);

        // Candidate selection now returns 0 (already backed up in dom-bak_1).
        let cands_after = db
            .select_v11_backup_candidates("bak_1", "dom-bak_1", None, false, false, None)
            .unwrap();
        assert!(cands_after.is_empty());
    }

    #[test]
    fn d8_verify_normal_dry_run_offline_mismatch_and_mid_run_disconnect_never_marks_missing() {
        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let db = V11Database::create_in_memory().unwrap();
        db.upsert_host("pc-1", "Main PC", "windows").unwrap();
        seed_storage_with_marker(
            &db,
            "pc-1",
            "hot_1",
            &hot_root,
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            "vol-hot-1",
        );

        let (fid1, _, _) =
            seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/a.jpg", b"aaa-111");
        let (fid2, _, _) =
            seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/b.jpg", b"bbb-222");

        // 1. Volume mismatch -> Fail Closed, neither file marked missing/corrupted!
        write_volume_id_marker(&hot_root, "vol-WRONG").unwrap();
        assert!(db
            .verify_storage_files(&V11VerifyStorageRequest {
                host_id: "pc-1",
                storage_id: "hot_1",
                path_prefix: None,
                older_than_ns: None,
                limit: None,
                mark_anomalies: true,
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .is_err());
        assert_eq!(db.scan_file_count("hot_1").unwrap(), 2);
        write_volume_id_marker(&hot_root, "vol-hot-1").unwrap();

        // 2. dry_run = true -> checks both files with ZERO DB writes!
        let before_ver: Option<i64> = db
            .conn
            .query_row(
                "SELECT last_verified_at FROM files WHERE id = ?1",
                params![fid1],
                |r| r.get(0),
            )
            .unwrap();
        let dry = db
            .verify_storage_files(&V11VerifyStorageRequest {
                host_id: "pc-1",
                storage_id: "hot_1",
                path_prefix: None,
                older_than_ns: None,
                limit: None,
                mark_anomalies: true,
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: true,
            })
            .unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.checked, 2);
        assert_eq!(dry.verified_ok, 2);
        let after_dry_ver: Option<i64> = db
            .conn
            .query_row(
                "SELECT last_verified_at FROM files WHERE id = ?1",
                params![fid1],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(before_ver, after_dry_ver);

        // 3. Mid-run disconnect right before 2nd file -> aborts Fail Closed and NEVER marks b.jpg missing!
        let disconnected_root = dir.path().join("hot_disconnected_tmp");
        let disconnect_hook = |idx: usize, root: &Path| {
            if idx == 1 {
                fs::rename(root, &disconnected_root).unwrap();
            }
        };
        let err = db
            .verify_storage_files_inner(
                &V11VerifyStorageRequest {
                    host_id: "pc-1",
                    storage_id: "hot_1",
                    path_prefix: None,
                    older_than_ns: None,
                    limit: None,
                    mark_anomalies: true,
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                Some(&disconnect_hook),
            )
            .unwrap_err()
            .to_string();
        assert!(err.to_lowercase().contains("offline"), "got: {err}");
        // Both files MUST remain 'present'!
        assert_eq!(db.scan_file_count("hot_1").unwrap(), 2);

        // Reconnect mount and corrupt b.jpg on disk -> online verified storage marks ONLY b.jpg corrupted!
        fs::rename(&disconnected_root, &hot_root).unwrap();
        fs::write(hot_root.join("2026/b.jpg"), b"CORRUPTED!").unwrap();
        let rep = db
            .verify_storage_files(&V11VerifyStorageRequest {
                host_id: "pc-1",
                storage_id: "hot_1",
                path_prefix: None,
                older_than_ns: None,
                limit: None,
                mark_anomalies: true,
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap();
        assert_eq!(rep.checked, 2);
        assert_eq!(rep.verified_ok, 1);
        assert_eq!(rep.corrupted, 1);
        assert_eq!(rep.anomalies[0].file_id, fid2);
        let p2: String = db
            .conn
            .query_row(
                "SELECT presence FROM files WHERE id = ?1",
                params![fid2],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(p2, "corrupted");
    }

    #[test]
    fn d8_move_preserves_original_on_verify_failure_mid_disconnect_low_space_and_preserves_asset_id() {
        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let arch_root = dir.path().join("archive");
        let bak_root = dir.path().join("backup");

        let db = V11Database::create_in_memory().unwrap();
        db.upsert_host("pc-1", "Main PC", "windows").unwrap();
        seed_storage_with_marker(
            &db,
            "pc-1",
            "hot_1",
            &hot_root,
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            "vol-hot-1",
        );
        seed_storage_with_marker(
            &db,
            "pc-1",
            "arch_1",
            &arch_root,
            StorageTier::Archive,
            AccessMode::Managed,
            BackupMode::None,
            "vol-arch-1",
        );
        seed_storage_with_marker(
            &db,
            "pc-1",
            "bak_1",
            &bak_root,
            StorageTier::Backup,
            AccessMode::Managed,
            BackupMode::Managed,
            "vol-bak-1",
        );

        let (fid, orig_aid, hash) = seed_file_on_disk_and_db(
            &db,
            "hot_1",
            &hot_root,
            "2026/IMG_900.JPG",
            b"precious-original-900",
        );
        let orig_pub: String = db
            .conn
            .query_row(
                "SELECT public_id FROM assets WHERE id = ?1",
                params![orig_aid],
                |r| r.get(0),
            )
            .unwrap();

        // 1. TierMove refuses backup storage as destination!
        assert!(db
            .move_file(&V11MoveFileRequest {
                op_group_id: "mv-bak",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "bak_1",
                dst_rel_path: "2026/IMG_900.JPG",
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .is_err());

        // 2. Insufficient free space -> Fail Closed, source untouched!
        let err_space = db
            .move_file(&V11MoveFileRequest {
                op_group_id: "mv-nospace",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "arch_1",
                dst_rel_path: "2026/IMG_900.JPG",
                min_free_bytes: 1000,
                available_bytes_override: Some(500),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap_err()
            .to_string();
        assert!(err_space.contains("insufficient free space"), "got: {err_space}");
        assert!(hot_root.join("2026/IMG_900.JPG").exists());

        // 3. Copy verification failure (corrupt temp file before verify) -> source MUST remain intact!
        let corrupt_tmp_hook = |tmp_path: &Path, _dst_root: &Path| {
            fs::write(tmp_path, b"CORRUPTED-IN-FLIGHT").unwrap();
        };
        let err_verify = db
            .move_file_inner(
                &V11MoveFileRequest {
                    op_group_id: "mv-corrupt",
                    host_id: "pc-1",
                    file_id: fid,
                    dst_storage_id: "arch_1",
                    dst_rel_path: "2026/IMG_900.JPG",
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &TransferTestHooks {
                    after_copied_before_verify: Some(&corrupt_tmp_hook),
                    ..Default::default()
                },
            )
            .unwrap_err()
            .to_string();
        assert!(err_verify.contains("hash mismatch"), "got: {err_verify}");
        assert_eq!(
            fs::read(hot_root.join("2026/IMG_900.JPG")).unwrap(),
            b"precious-original-900"
        );
        assert!(!arch_root.join("2026/IMG_900.JPG").exists());
        assert_eq!(db.count_pending_journal().unwrap(), 0);
        assert_eq!(db.list_failed_journal_ids_by_group("mv-corrupt").unwrap().len(), 1);

        // 4. Mid-operation volume swap right before source removal -> source MUST remain intact!
        let swapped = Cell::new(false);
        let swap_hook = |_src_root: &Path, dst_root: &Path| {
            write_volume_id_marker(dst_root, "vol-SWAPPED-MID-MOVE").unwrap();
            swapped.set(true);
        };
        let err_swap = db
            .move_file_inner(
                &V11MoveFileRequest {
                    op_group_id: "mv-swap",
                    host_id: "pc-1",
                    file_id: fid,
                    dst_storage_id: "arch_1",
                    dst_rel_path: "2026/IMG_900.JPG",
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &TransferTestHooks {
                    after_verified_before_remove_src: Some(&swap_hook),
                    ..Default::default()
                },
            )
            .unwrap_err()
            .to_string();
        assert!(swapped.get());
        assert!(err_swap.to_lowercase().contains("mismatch"), "got: {err_swap}");
        // Source file MUST STILL EXIST untouched!
        assert_eq!(
            fs::read(hot_root.join("2026/IMG_900.JPG")).unwrap(),
            b"precious-original-900"
        );
        assert_eq!(db.count_pending_journal().unwrap(), 0);
        // Restore correct volume marker and clean up the staged destination copy from the aborted move.
        write_volume_id_marker(&arch_root, "vol-arch-1").unwrap();
        let _ = fs::remove_file(arch_root.join("2026/IMG_900.JPG"));

        // 5. dry_run = true -> ZERO DB and ZERO disk mutations!
        let gen_before = db.catalog_generation().unwrap();
        let dry = db
            .move_file(&V11MoveFileRequest {
                op_group_id: "mv-dry",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "arch_1",
                dst_rel_path: "2026/IMG_900.JPG",
                min_free_bytes: 100,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: true,
            })
            .unwrap();
        assert!(dry.dry_run);
        assert!(hot_root.join("2026/IMG_900.JPG").exists());
        assert!(!arch_root.join("2026/IMG_900.JPG").exists());
        assert_eq!(db.catalog_generation().unwrap(), gen_before);

        // 6. Real move succeeds, removes source ONLY after verify, preserves Asset ID & public_id!
        let moved = db
            .move_file(&V11MoveFileRequest {
                op_group_id: "mv-real",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "arch_1",
                dst_rel_path: "2026/IMG_900.JPG",
                min_free_bytes: 100,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap();
        assert!(!moved.dry_run);
        assert_eq!(moved.asset_id, Some(orig_aid));
        assert_eq!(moved.resulting_file_id, fid);
        assert_eq!(moved.hash_hex, hash);
        assert!(!hot_root.join("2026/IMG_900.JPG").exists());
        assert_eq!(
            fs::read(arch_root.join("2026/IMG_900.JPG")).unwrap(),
            b"precious-original-900"
        );
        assert_eq!(db.count_pending_journal().unwrap(), 0);
        assert!(db.verify_journal_pending_consistency().unwrap().is_consistent());
        let (new_sid, new_aid, new_pub): (String, i64, String) = db
            .conn
            .query_row(
                "SELECT s.id, f.asset_id, a.public_id
                 FROM files f
                 JOIN storage_config s ON s.storage_key = f.storage_key
                 JOIN assets a ON a.id = f.asset_id
                 WHERE f.id = ?1",
                params![fid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(new_sid, "arch_1");
        assert_eq!(new_aid, orig_aid);
        assert_eq!(new_pub, orig_pub);
        // Verify VOLUME_ID_FILENAME remained intact on both roots.
        assert!(hot_root.join(VOLUME_ID_FILENAME).exists());
        assert!(arch_root.join(VOLUME_ID_FILENAME).exists());
    }

    #[test]
    fn d8_mid_operation_disconnect_and_toctou_differing_destination_preserve_source_and_journal() {
        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let bak_root = dir.path().join("bak");
        let arch_root = dir.path().join("arch");

        let db = V11Database::create_in_memory().unwrap();
        db.upsert_host("pc-1", "Main PC", "windows").unwrap();
        seed_storage_with_marker(
            &db,
            "pc-1",
            "hot_1",
            &hot_root,
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            "vol-hot-1",
        );
        seed_storage_with_marker(
            &db,
            "pc-1",
            "bak_1",
            &bak_root,
            StorageTier::Backup,
            AccessMode::Managed,
            BackupMode::Managed,
            "vol-bak-1",
        );
        seed_storage_with_marker(
            &db,
            "pc-1",
            "arch_1",
            &arch_root,
            StorageTier::Archive,
            AccessMode::Managed,
            BackupMode::None,
            "vol-arch-1",
        );

        let (fid, _, _) =
            seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/race.jpg", b"abc-original");

        // 1. Mid-operation disconnect right after Planned -> Fail Closed, source intact, journal failed.
        let bak_disconnected = dir.path().join("bak_disconnected_tmp");
        let disconnect_hook = |_src_root: &Path, dst_root: &Path| {
            fs::rename(dst_root, &bak_disconnected).unwrap();
        };
        let err_disc = db
            .backup_file_inner(
                &V11BackupFileRequest {
                    op_group_id: "bak-disc",
                    host_id: "pc-1",
                    file_id: fid,
                    dst_storage_id: "bak_1",
                    dst_rel_path: "2026/race.jpg",
                    dst_sealed: false,
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &TransferTestHooks {
                    after_planned: Some(&disconnect_hook),
                    ..Default::default()
                },
            )
            .unwrap_err()
            .to_string();
        assert!(err_disc.to_lowercase().contains("offline"), "got: {err_disc}");
        assert_eq!(fs::read(hot_root.join("2026/race.jpg")).unwrap(), b"abc-original");
        assert_eq!(db.count_pending_journal().unwrap(), 0);
        assert_eq!(db.list_failed_journal_ids_by_group("bak-disc").unwrap().len(), 1);
        // Reconnect backup root.
        fs::rename(&bak_disconnected, &bak_root).unwrap();

        // 2. TOCTOU race: differing file appears at dst_path right after Planned ->
        //    MUST re-measure, refuse overwrite, preserve both files, and record measured actual_hash!
        let toctou_hook = |_src_root: &Path, dst_root: &Path| {
            let p = dst_root.join("2026/race.jpg");
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, b"xyz-concurrent").unwrap();
        };
        let err_toctou = db
            .backup_file_inner(
                &V11BackupFileRequest {
                    op_group_id: "bak-toctou",
                    host_id: "pc-1",
                    file_id: fid,
                    dst_storage_id: "bak_1",
                    dst_rel_path: "2026/race.jpg",
                    dst_sealed: false,
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &TransferTestHooks {
                    after_planned: Some(&toctou_hook),
                    ..Default::default()
                },
            )
            .unwrap_err()
            .to_string();
        assert!(err_toctou.contains("differing content"), "got: {err_toctou}");
        assert_eq!(fs::read(bak_root.join("2026/race.jpg")).unwrap(), b"xyz-concurrent");
        let (_, xyz_hash) =
            hash_file_with_algo(&bak_root.join("2026/race.jpg"), HashAlgorithm::Blake3).unwrap();
        let failed = db.list_failed_journal_ids_by_group("bak-toctou").unwrap();
        assert_eq!(failed.len(), 1);
        let jrow = db.get_journal_entry(failed[0]).unwrap().unwrap();
        assert_eq!(jrow.state, "failed");
        assert_eq!(jrow.actual_hash.as_deref(), Some(xyz_hash.as_str()));

        // 3. External source modification right before source removal in move ->
        //    MUST refuse to delete source and record failed journal!
        let edit_src_hook = |src_root: &Path, _dst_root: &Path| {
            fs::write(src_root.join("2026/race.jpg"), b"externally-edited-src").unwrap();
        };
        let err_src_edit = db
            .move_file_inner(
                &V11MoveFileRequest {
                    op_group_id: "mv-src-edit",
                    host_id: "pc-1",
                    file_id: fid,
                    dst_storage_id: "arch_1",
                    dst_rel_path: "2026/race.jpg",
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &TransferTestHooks {
                    after_verified_before_remove_src: Some(&edit_src_hook),
                    ..Default::default()
                },
            )
            .unwrap_err()
            .to_string();
        assert!(
            err_src_edit.contains("modified externally"),
            "got: {err_src_edit}"
        );
        // Externally edited source MUST NOT be deleted!
        assert_eq!(
            fs::read(hot_root.join("2026/race.jpg")).unwrap(),
            b"externally-edited-src"
        );
        assert_eq!(db.count_pending_journal().unwrap(), 0);
        assert!(db.verify_journal_pending_consistency().unwrap().is_consistent());
    }

    #[test]
    fn d8_host_scoped_isolation_refuses_operations_on_unmounted_second_host() {
        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let bak_root = dir.path().join("bak");
        let arch_root = dir.path().join("arch");

        let db = V11Database::create_in_memory().unwrap();
        db.upsert_host("pc-1", "Host 1", "windows").unwrap();
        db.upsert_host("pc-2", "Host 2", "freebsd").unwrap();

        // Mounted ONLY on pc-1 (unmounted on pc-2).
        seed_storage_with_marker(
            &db,
            "pc-1",
            "hot_1",
            &hot_root,
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            "vol-hot-1",
        );
        seed_storage_with_marker(
            &db,
            "pc-1",
            "bak_1",
            &bak_root,
            StorageTier::Backup,
            AccessMode::Managed,
            BackupMode::Managed,
            "vol-bak-1",
        );
        seed_storage_with_marker(
            &db,
            "pc-1",
            "arch_1",
            &arch_root,
            StorageTier::Archive,
            AccessMode::Managed,
            BackupMode::None,
            "vol-arch-1",
        );

        let (fid, _, _) =
            seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/host.jpg", b"host-bytes");

        // All three operations succeed on pc-1 (verified via dry_run) but MUST fail closed on pc-2!
        assert!(db
            .backup_file(&V11BackupFileRequest {
                op_group_id: "h2-bak",
                host_id: "pc-2",
                file_id: fid,
                dst_storage_id: "bak_1",
                dst_rel_path: "2026/host.jpg",
                dst_sealed: false,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .is_err());
        assert!(db
            .verify_storage_files(&V11VerifyStorageRequest {
                host_id: "pc-2",
                storage_id: "hot_1",
                path_prefix: None,
                older_than_ns: None,
                limit: None,
                mark_anomalies: true,
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .is_err());
        assert!(db
            .move_file(&V11MoveFileRequest {
                op_group_id: "h2-mv",
                host_id: "pc-2",
                file_id: fid,
                dst_storage_id: "arch_1",
                dst_rel_path: "2026/host.jpg",
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .is_err());

        // File on hot_1 MUST remain 'present' and untouched!
        assert_eq!(db.scan_file_count("hot_1").unwrap(), 1);
        assert!(hot_root.join("2026/host.jpg").exists());
    }

    #[test]
    fn review_p0_1_move_same_physical_file_case_only_alias_rejected_and_preserves_original() {
        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");

        let db = V11Database::create_in_memory().unwrap();
        db.upsert_host("pc-1", "Main PC", "windows").unwrap();
        seed_storage_with_marker(
            &db,
            "pc-1",
            "hot_1",
            &hot_root,
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            "vol-hot-1",
        );
        // Also mount a second storage ID aliased to the EXACT same physical directory to test
        // cross-storage same-physical-file protection as well.
        let alias_cfg = mk_storage(
            "hot_alias",
            hot_root.clone(),
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            Some("vol-hot-1"),
        );
        db.upsert_storage_config(&alias_cfg, false).unwrap();
        db.upsert_storage_mount("hot_alias", "pc-1", &hot_root).unwrap();

        let (fid, _, _) = seed_file_on_disk_and_db(
            &db,
            "hot_1",
            &hot_root,
            "2026/X.JPG",
            b"only-copy-on-earth",
        );

        // 1. Same storage, case-only alias (`2026/X.JPG` -> `2026/x.jpg`) MUST be refused (dry_run & real)!
        for dry in [true, false] {
            let err = db
                .move_file(&V11MoveFileRequest {
                    op_group_id: "mv-case-alias",
                    host_id: "pc-1",
                    file_id: fid,
                    dst_storage_id: "hot_1",
                    dst_rel_path: "2026/x.jpg",
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: dry,
                })
                .unwrap_err()
                .to_string();
            assert!(err.contains("self-move"), "got: {err}");
        }

        // 2. Different storage ID aliased to the SAME physical directory -> ALSO refused!
        let err_alias = db
            .move_file(&V11MoveFileRequest {
                op_group_id: "mv-dir-alias",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "hot_alias",
                dst_rel_path: "2026/X.JPG",
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap_err()
            .to_string();
        assert!(err_alias.contains("same physical file"), "got: {err_alias}");

        // Original file MUST still exist on disk, and NO committed journal entry may exist!
        assert_eq!(
            fs::read(hot_root.join("2026/X.JPG")).unwrap(),
            b"only-copy-on-earth"
        );
        let committed_count: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM journal_history WHERE state = 'committed'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(committed_count, 0);
        assert_eq!(db.count_pending_journal().unwrap(), 0);
    }

    #[test]
    fn review_p0_2_backup_and_move_never_overwrite_concurrent_file_appeared_before_publish() {
        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let bak_root = dir.path().join("bak");
        let arch_root = dir.path().join("arch");

        let db = V11Database::create_in_memory().unwrap();
        db.upsert_host("pc-1", "Main PC", "windows").unwrap();
        seed_storage_with_marker(
            &db,
            "pc-1",
            "hot_1",
            &hot_root,
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            "vol-hot-1",
        );
        seed_storage_with_marker(
            &db,
            "pc-1",
            "bak_1",
            &bak_root,
            StorageTier::Backup,
            AccessMode::Managed,
            BackupMode::Managed,
            "vol-bak-1",
        );
        seed_storage_with_marker(
            &db,
            "pc-1",
            "arch_1",
            &arch_root,
            StorageTier::Archive,
            AccessMode::Managed,
            BackupMode::None,
            "vol-arch-1",
        );

        let (fid, _, _) =
            seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/pub.jpg", b"source-abc");

        // Hook injects a differing file at `dst_path` AFTER tmp hash verification, RIGHT BEFORE publish!
        let concurrent_appear = |_tmp_path: &Path, dst_path: &Path| {
            fs::write(dst_path, b"concurrent-xyz-must-survive").unwrap();
        };

        // 1. Backup: concurrent arrival right before publish MUST NOT overwrite `concurrent-xyz-must-survive`!
        let err_bak = db
            .backup_file_inner(
                &V11BackupFileRequest {
                    op_group_id: "bak-pub-race",
                    host_id: "pc-1",
                    file_id: fid,
                    dst_storage_id: "bak_1",
                    dst_rel_path: "2026/pub.jpg",
                    dst_sealed: false,
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &TransferTestHooks {
                    after_verify_before_publish: Some(&concurrent_appear),
                    ..Default::default()
                },
            )
            .unwrap_err()
            .to_string();
        assert!(err_bak.contains("differing content"), "got: {err_bak}");
        assert_eq!(
            fs::read(bak_root.join("2026/pub.jpg")).unwrap(),
            b"concurrent-xyz-must-survive"
        );
        assert_eq!(fs::read(hot_root.join("2026/pub.jpg")).unwrap(), b"source-abc");
        let (_, bak_xyz_hash) =
            hash_file_with_algo(&bak_root.join("2026/pub.jpg"), HashAlgorithm::Blake3).unwrap();
        let bak_failed = db.list_failed_journal_ids_by_group("bak-pub-race").unwrap();
        assert_eq!(bak_failed.len(), 1);
        assert_eq!(
            db.get_journal_entry(bak_failed[0])
                .unwrap()
                .unwrap()
                .actual_hash
                .as_deref(),
            Some(bak_xyz_hash.as_str())
        );

        // 2. Move: concurrent arrival right before publish MUST NOT overwrite dst NOR delete source!
        let err_mv = db
            .move_file_inner(
                &V11MoveFileRequest {
                    op_group_id: "mv-pub-race",
                    host_id: "pc-1",
                    file_id: fid,
                    dst_storage_id: "arch_1",
                    dst_rel_path: "2026/pub.jpg",
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &TransferTestHooks {
                    after_verify_before_publish: Some(&concurrent_appear),
                    ..Default::default()
                },
            )
            .unwrap_err()
            .to_string();
        assert!(err_mv.contains("differing content"), "got: {err_mv}");
        assert_eq!(
            fs::read(arch_root.join("2026/pub.jpg")).unwrap(),
            b"concurrent-xyz-must-survive"
        );
        assert_eq!(fs::read(hot_root.join("2026/pub.jpg")).unwrap(), b"source-abc");
        let mv_failed = db.list_failed_journal_ids_by_group("mv-pub-race").unwrap();
        assert_eq!(mv_failed.len(), 1);
        assert_eq!(db.count_pending_journal().unwrap(), 0);
        assert!(db.verify_journal_pending_consistency().unwrap().is_consistent());
    }

    #[test]
    fn review_p1_3a_move_and_backup_reject_known_dst_db_conflict_before_copy_or_source_removal() {
        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let arch_root = dir.path().join("arch");
        let bak_root = dir.path().join("bak");

        let db = V11Database::create_in_memory().unwrap();
        db.upsert_host("pc-1", "Main PC", "windows").unwrap();
        seed_storage_with_marker(
            &db,
            "pc-1",
            "hot_1",
            &hot_root,
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            "vol-hot-1",
        );
        seed_storage_with_marker(
            &db,
            "pc-1",
            "arch_1",
            &arch_root,
            StorageTier::Archive,
            AccessMode::Managed,
            BackupMode::None,
            "vol-arch-1",
        );
        seed_storage_with_marker(
            &db,
            "pc-1",
            "bak_1",
            &bak_root,
            StorageTier::Backup,
            AccessMode::Managed,
            BackupMode::Managed,
            "vol-bak-1",
        );

        let (src_fid, _, _) =
            seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/c.jpg", b"src-content-AAA");
        // Seed differing content at arch_1 and bak_1 in DB, then delete the physical files on disk.
        seed_file_on_disk_and_db(&db, "arch_1", &arch_root, "2026/c.jpg", b"dst-other-BBB");
        fs::remove_file(arch_root.join("2026/c.jpg")).unwrap();
        seed_file_on_disk_and_db(&db, "bak_1", &bak_root, "2026/c.jpg", b"dst-other-CCC");
        fs::remove_file(bak_root.join("2026/c.jpg")).unwrap();

        // Move MUST fail BEFORE copying or deleting source (in both dry_run and real)!
        for dry in [true, false] {
            let err = db
                .move_file(&V11MoveFileRequest {
                    op_group_id: "mv-db-conflict",
                    host_id: "pc-1",
                    file_id: src_fid,
                    dst_storage_id: "arch_1",
                    dst_rel_path: "2026/c.jpg",
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: dry,
                })
                .unwrap_err()
                .to_string();
            assert!(err.contains("differing content_id"), "got: {err}");
        }
        assert_eq!(fs::read(hot_root.join("2026/c.jpg")).unwrap(), b"src-content-AAA");
        assert!(!arch_root.join("2026/c.jpg").exists());

        // Backup MUST also fail BEFORE copying!
        for dry in [true, false] {
            let err = db
                .backup_file(&V11BackupFileRequest {
                    op_group_id: "bak-db-conflict",
                    host_id: "pc-1",
                    file_id: src_fid,
                    dst_storage_id: "bak_1",
                    dst_rel_path: "2026/c.jpg",
                    dst_sealed: false,
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: dry,
                })
                .unwrap_err()
                .to_string();
            assert!(err.contains("differing content_id"), "got: {err}");
        }
        assert!(!bak_root.join("2026/c.jpg").exists());
        assert_eq!(db.count_pending_journal().unwrap(), 0);
    }

    #[test]
    fn review_p1_3b_move_preserves_verified_pending_journal_if_db_commit_fails_after_source_removal()
    {
        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let arch_root = dir.path().join("arch");

        let db = V11Database::create_in_memory().unwrap();
        db.upsert_host("pc-1", "Main PC", "windows").unwrap();
        seed_storage_with_marker(
            &db,
            "pc-1",
            "hot_1",
            &hot_root,
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            "vol-hot-1",
        );
        let sk_arch = seed_storage_with_marker(
            &db,
            "pc-1",
            "arch_1",
            &arch_root,
            StorageTier::Archive,
            AccessMode::Managed,
            BackupMode::None,
            "vol-arch-1",
        );

        let (src_fid, _, _) =
            seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/postrm.jpg", b"payload-777");

        // Simulate a DB conflict appearing AFTER source removal, right before step 8 DB commit!
        let inject_db_conflict_after_remove = |_src_root: &Path, _dst_root: &Path| {
            db.conn
                .execute(
                    "INSERT INTO contents (hash_algo, hash_hex, byte_size, media_kind, format, created_at)
                     VALUES ('blake3', 'other_concurrent_hash', 11, 'image', 'jpg', 1000)",
                    [],
                )
                .unwrap();
            let other_cid = db.conn.last_insert_rowid();
            db.conn
                .execute(
                    "INSERT INTO files (
                        storage_key, rel_path, file_name, file_stem, ext,
                        byte_size, mtime_ns, content_id, role, presence, created_at, updated_at
                     ) VALUES (?1, '2026/postrm.jpg', 'postrm.jpg', 'postrm', '.jpg', 11, 1000, ?2, 'original', 'present', 1000, 1000)",
                    params![sk_arch, other_cid],
                )
                .unwrap();
        };

        let err = db
            .move_file_inner(
                &V11MoveFileRequest {
                    op_group_id: "mv-postrm-fail",
                    host_id: "pc-1",
                    file_id: src_fid,
                    dst_storage_id: "arch_1",
                    dst_rel_path: "2026/postrm.jpg",
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &TransferTestHooks {
                    after_remove_src_before_db_commit: Some(&inject_db_conflict_after_remove),
                    ..Default::default()
                },
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("differing content_id"), "got: {err}");

        // Destination copy MUST be intact on disk, and journal MUST stay 'verified' with live
        // `journal_pending` reference intact so D10b recover & D11b migration gate can track it!
        assert_eq!(
            fs::read(arch_root.join("2026/postrm.jpg")).unwrap(),
            b"payload-777"
        );
        assert_eq!(db.count_pending_journal().unwrap(), 1);
        let consistency = db.verify_journal_pending_consistency().unwrap();
        assert!(consistency.is_consistent());
        let pending_id = consistency.pending_ids[0];
        let jrow = db.get_journal_entry(pending_id).unwrap().unwrap();
        assert_eq!(jrow.state, "verified");
        assert!(
            jrow.error_message
                .as_deref()
                .unwrap_or("")
                .contains("differing content_id"),
            "error_message should record commit failure: {:?}",
            jrow.error_message
        );
    }

    #[test]
    fn rereview_p1_1_backup_rejects_hardlink_to_source_while_accepting_independent_identical_copy()
    {
        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let bak_root = dir.path().join("bak");

        let db = V11Database::create_in_memory().unwrap();
        db.upsert_host("pc-1", "Main PC", "windows").unwrap();
        seed_storage_with_marker(
            &db,
            "pc-1",
            "hot_1",
            &hot_root,
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            "vol-hot-1",
        );
        seed_storage_with_marker(
            &db,
            "pc-1",
            "bak_1",
            &bak_root,
            StorageTier::Backup,
            AccessMode::Managed,
            BackupMode::Managed,
            "vol-bak-1",
        );

        let (fid, _, hash) =
            seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/hl.jpg", b"original-hl-data");
        let src_path = hot_root.join("2026/hl.jpg");
        let dst_path = bak_root.join("2026/hl.jpg");
        fs::create_dir_all(dst_path.parent().unwrap()).unwrap();

        // 1. Pre-existing hard link to source at destination -> MUST be rejected (dry_run & real)!
        fs::hard_link(&src_path, &dst_path).unwrap();
        for dry in [true, false] {
            let err = db
                .backup_file(&V11BackupFileRequest {
                    op_group_id: "bak-hl-pre",
                    host_id: "pc-1",
                    file_id: fid,
                    dst_storage_id: "bak_1",
                    dst_rel_path: "2026/hl.jpg",
                    dst_sealed: false,
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: dry,
                })
                .unwrap_err()
                .to_string();
            assert!(err.contains("same physical file"), "got: {err}");
        }
        assert_eq!(db.scan_file_count("bak_1").unwrap(), 0);
        fs::remove_file(&dst_path).unwrap();

        // 2. Concurrent hard link appearing right after Planned -> MUST be rejected & journal failed!
        let src_for_hook = src_path.clone();
        let hl_race_hook = move |_src_root: &Path, dst_root: &Path| {
            let p = dst_root.join("2026/hl.jpg");
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::hard_link(&src_for_hook, &p).unwrap();
        };
        let err_race = db
            .backup_file_inner(
                &V11BackupFileRequest {
                    op_group_id: "bak-hl-race",
                    host_id: "pc-1",
                    file_id: fid,
                    dst_storage_id: "bak_1",
                    dst_rel_path: "2026/hl.jpg",
                    dst_sealed: false,
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &TransferTestHooks {
                    after_planned: Some(&hl_race_hook),
                    ..Default::default()
                },
            )
            .unwrap_err()
            .to_string();
        assert!(err_race.contains("same physical file"), "got: {err_race}");
        assert_eq!(db.scan_file_count("bak_1").unwrap(), 0);
        assert_eq!(db.list_failed_journal_ids_by_group("bak-hl-race").unwrap().len(), 1);
        fs::remove_file(&dst_path).unwrap();

        // 3. Independent file with identical content -> MUST succeed and remain independent of source!
        fs::write(&dst_path, b"original-hl-data").unwrap();
        let ok = db
            .backup_file(&V11BackupFileRequest {
                op_group_id: "bak-independent-same",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "bak_1",
                dst_rel_path: "2026/hl.jpg",
                dst_sealed: false,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap();
        assert!(ok.already_present_identical);
        assert_eq!(ok.hash_hex, hash);
        assert_eq!(db.scan_file_count("bak_1").unwrap(), 1);
        // Overwriting source MUST NOT alter the independent backup file!
        fs::write(&src_path, b"mutated-src-only").unwrap();
        assert_eq!(fs::read(&dst_path).unwrap(), b"original-hl-data");
    }

    #[test]
    fn rereview_p1_2_backup_verifies_published_dst_and_fails_with_actual_hash_if_tmp_mutated_before_publish()
    {
        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let bak_root = dir.path().join("bak");

        let db = V11Database::create_in_memory().unwrap();
        db.upsert_host("pc-1", "Main PC", "windows").unwrap();
        seed_storage_with_marker(
            &db,
            "pc-1",
            "hot_1",
            &hot_root,
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            "vol-hot-1",
        );
        seed_storage_with_marker(
            &db,
            "pc-1",
            "bak_1",
            &bak_root,
            StorageTier::Backup,
            AccessMode::Managed,
            BackupMode::Managed,
            "vol-bak-1",
        );

        let (fid, _, _) =
            seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/ver.jpg", b"original");

        // Mutate the verified temp file to same-length different bytes RIGHT BEFORE publish!
        let mutate_tmp_hook = |tmp_path: &Path, _dst_path: &Path| {
            fs::write(tmp_path, b"modified").unwrap();
        };

        let err = db
            .backup_file_inner(
                &V11BackupFileRequest {
                    op_group_id: "bak-postpub-verify",
                    host_id: "pc-1",
                    file_id: fid,
                    dst_storage_id: "bak_1",
                    dst_rel_path: "2026/ver.jpg",
                    dst_sealed: false,
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &TransferTestHooks {
                    after_verify_before_publish: Some(&mutate_tmp_hook),
                    ..Default::default()
                },
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("hash mismatch"), "got: {err}");

        // Source MUST be intact, backup catalog MUST have 0 files, and journal MUST be `failed`
        // with `actual_hash` equal to the measured hash of "modified"!
        assert_eq!(fs::read(hot_root.join("2026/ver.jpg")).unwrap(), b"original");
        assert_eq!(db.scan_file_count("bak_1").unwrap(), 0);
        let (_, modified_hash) =
            hash_file_with_algo(&bak_root.join("2026/ver.jpg"), HashAlgorithm::Blake3).unwrap();
        let failed = db
            .list_failed_journal_ids_by_group("bak-postpub-verify")
            .unwrap();
        assert_eq!(failed.len(), 1);
        let jrow = db.get_journal_entry(failed[0]).unwrap().unwrap();
        assert_eq!(jrow.state, "failed");
        assert_eq!(jrow.actual_hash.as_deref(), Some(modified_hash.as_str()));
        assert_eq!(db.count_pending_journal().unwrap(), 0);
        assert!(db.verify_journal_pending_consistency().unwrap().is_consistent());
    }

    #[test]
    fn rereview2_p1_backup_rejects_volume_swap_before_publish_even_with_identical_content() {
        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let bak_root = dir.path().join("bak");
        let bak_stashed = dir.path().join("bak_original_vol_stashed");

        let db = V11Database::create_in_memory().unwrap();
        db.upsert_host("pc-1", "Main PC", "windows").unwrap();
        seed_storage_with_marker(
            &db,
            "pc-1",
            "hot_1",
            &hot_root,
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            "vol-hot-1",
        );
        seed_storage_with_marker(
            &db,
            "pc-1",
            "bak_1",
            &bak_root,
            StorageTier::Backup,
            AccessMode::Managed,
            BackupMode::Managed,
            "vol-bak-1",
        );

        let (fid, _, _) =
            seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/x.jpg", b"identical-payload");

        // Right before publish, swap bak_root out to bak_stashed and place a DIFFERENT volume
        // (`vol-other-2`) at the exact same mount path containing an identical `2026/x.jpg`!
        let bak_root_for_hook = bak_root.clone();
        let bak_stashed_for_hook = bak_stashed.clone();
        let swap_volume_hook = move |_tmp_path: &Path, dst_path: &Path| {
            fs::rename(&bak_root_for_hook, &bak_stashed_for_hook).unwrap();
            fs::create_dir_all(dst_path.parent().unwrap()).unwrap();
            write_volume_id_marker(&bak_root_for_hook, "vol-other-2").unwrap();
            fs::write(dst_path, b"identical-payload").unwrap();
        };

        let err = db
            .backup_file_inner(
                &V11BackupFileRequest {
                    op_group_id: "bak-vol-swap",
                    host_id: "pc-1",
                    file_id: fid,
                    dst_storage_id: "bak_1",
                    dst_rel_path: "2026/x.jpg",
                    dst_sealed: false,
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &TransferTestHooks {
                    after_verify_before_publish: Some(&swap_volume_hook),
                    ..Default::default()
                },
            )
            .unwrap_err()
            .to_string();
        assert!(err.to_lowercase().contains("mismatch"), "got: {err}");

        // Source and swapped-volume files MUST both remain intact; bak_1 MUST have 0 present files;
        // journal MUST be 'failed' (NOT 'committed') with 0 pending references!
        assert_eq!(
            fs::read(hot_root.join("2026/x.jpg")).unwrap(),
            b"identical-payload"
        );
        assert_eq!(
            fs::read(bak_root.join("2026/x.jpg")).unwrap(),
            b"identical-payload"
        );
        assert!(!bak_stashed.join("2026/x.jpg").exists());
        assert_eq!(db.scan_file_count("bak_1").unwrap(), 0);
        let committed: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM journal_history WHERE op_group_id = 'bak-vol-swap' AND state = 'committed'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(committed, 0);
        assert_eq!(
            db.list_failed_journal_ids_by_group("bak-vol-swap")
                .unwrap()
                .len(),
            1
        );
        assert_eq!(db.count_pending_journal().unwrap(), 0);
        assert!(db.verify_journal_pending_consistency().unwrap().is_consistent());
    }
}
