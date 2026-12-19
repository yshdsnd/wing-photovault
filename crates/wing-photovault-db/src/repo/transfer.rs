//! D8: Catalog host-scoped `backup`, `verify`, and `move` operations unified on
//! D3a live mount observation (`verify_live_for_operation`) and D10a journal tracking.
//!
//! Design contract: `docs/development/ROADMAP.md` §5-4 (D8 / Issue #70), `docs/development/schema-v11.md`,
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
use std::path::{Path, PathBuf};

use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::Serialize;
use uuid::Uuid;
use wing_photovault_core::hashing::hash_file;
use wing_photovault_core::model::{HashAlgorithm, MediaKind};
use wing_photovault_core::platform::available_disk_bytes;

use crate::error::{DbError, DbResult};
use crate::model::{JournalEntryInput, JournalOpType, JournalState};
use crate::repo::assets::bump_catalog_generation;
use crate::repo::journal::{ensure_journal_verified_pending_in_tx, transition_journal_state_in_tx};
use crate::repo::retention::{
    ensure_path_not_reserved_by_retained, ensure_physical_path_not_aliased_to_retained,
    rel_paths_case_eq,
};
use crate::repo::storage::{
    ensure_path_contained_in_root, validate_safe_rel_path, IdentityRequirement, StoragePolicy,
};
use crate::repo::time::now_utc_ns;
use crate::database::{Database, FileIdentity};

// ---------------------------------------------------------------------------
// Public Types
// ---------------------------------------------------------------------------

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

/// Request for host-verified backup of a single cataloged file to a managed backup storage.
#[derive(Debug, Clone)]
pub struct BackupFileRequest<'a> {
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

/// Result of a single backup operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BackupFileOutcome {
    pub dry_run: bool,
    pub already_present_identical: bool,
    pub dst_file_id: Option<i64>,
    pub journal_id: Option<i64>,
    pub hash_algo: HashAlgorithm,
    pub hash_hex: String,
    pub byte_size: u64,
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

/// Request for host-verified integrity verification on a storage.
#[derive(Debug, Clone)]
pub struct VerifyStorageRequest<'a> {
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

/// Per-file anomaly recorded during verification (only when storage remained online & verified).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VerifyAnomaly {
    pub file_id: i64,
    pub rel_path: String,
    pub kind: String, // "missing" | "corrupted"
    pub expected_hash: String,
    pub actual_hash: Option<String>,
    pub expected_size: u64,
    pub actual_size: Option<u64>,
}

/// Summary report of integrity verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VerifyReport {
    pub dry_run: bool,
    pub checked: u64,
    pub verified_ok: u64,
    pub missing: u64,
    pub corrupted: u64,
    pub anomalies: Vec<VerifyAnomaly>,
}

/// Request for host-verified tier move of a single cataloged file.
#[derive(Debug, Clone)]
pub struct MoveFileRequest<'a> {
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

/// Result of a single tier move operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MoveFileOutcome {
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

pub(crate) fn split_rel_path_parts(rel_path: &str) -> (String, String, String) {
    let file_name = rel_path.rsplit('/').next().unwrap_or(rel_path).to_string();
    let (file_stem, ext) = match file_name.rfind('.') {
        Some(idx) if idx > 0 => (file_name[..idx].to_string(), file_name[idx..].to_string()),
        _ => (file_name.clone(), String::new()),
    };
    (file_name, file_stem, ext)
}

pub(crate) fn parse_hash_algo(raw: &str) -> HashAlgorithm {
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

pub(crate) fn hash_file_with_algo(path: &Path, algo: HashAlgorithm) -> DbResult<(u64, String)> {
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

pub(crate) fn resolve_storage_key(conn: &rusqlite::Connection, storage_id: &str) -> DbResult<i64> {
    conn.query_row(
        "SELECT storage_key FROM storage_config WHERE id = ?1",
        params![storage_id],
        |r| r.get(0),
    )
    .optional()?
    .ok_or_else(|| DbError::InvalidInput(format!("unknown storage '{storage_id}'")))
}

pub(crate) fn check_free_space(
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

#[derive(Debug, Clone)]
pub(crate) struct ExpectedMount {
    pub(crate) storage_id: String,
    pub(crate) root_path: PathBuf,
    pub(crate) expected_volume_id: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct OwnedTmpFile {
    pub(crate) path: PathBuf,
    pub(crate) rel_path: String,
    pub(crate) identity: Option<FileIdentity>,
}

pub(crate) fn make_tmp_rel_path(dst_rel_path: &str, tmp_name: &str) -> String {
    match dst_rel_path.rfind('/') {
        Some(idx) => format!("{}/{tmp_name}", &dst_rel_path[..idx]),
        None => tmp_name.to_string(),
    }
}

pub(crate) struct StreamCopyOutcome {
    pub(crate) created: bool,
    pub(crate) identity: Option<FileIdentity>,
    pub(crate) result: DbResult<()>,
}

/// Exclusively create `tmp_path` (`create_new(true)`), capture its OS physical file identity
/// BEFORE copying any payload, and stream-copy `src_path` into it.
///
/// Strictly distinguishes file creation (`created`) from OS identity acquisition (`identity`):
/// - If `create_new(true)` fails, `created == false` so an existing file at `tmp_path` is never
///   treated as our temporary file.
/// - If `create_new(true)` succeeds but OS identity cannot be obtained, aborts immediately BEFORE
///   copying with `created == true, identity == None` so the caller preserves the unverified file
///   and records `uncleaned_tmp` in `journal_history` without panicking.
pub(crate) fn stream_copy_to_tmp(
    src_path: &Path,
    tmp_path: &Path,
    force_identity_none: bool,
) -> StreamCopyOutcome {
    let mut src_f = match File::open(src_path) {
        Ok(f) => f,
        Err(e) => {
            return StreamCopyOutcome {
                created: false,
                identity: None,
                result: Err(e.into()),
            };
        }
    };
    let mut tmp_f = match OpenOptions::new().write(true).create_new(true).open(tmp_path) {
        Ok(f) => f,
        Err(e) => {
            return StreamCopyOutcome {
                created: false,
                identity: None,
                result: Err(e.into()),
            };
        }
    };
    let identity = if force_identity_none {
        None
    } else {
        FileIdentity::from_file(&tmp_f)
    };
    if identity.is_none() {
        return StreamCopyOutcome {
            created: true,
            identity: None,
            result: Err(DbError::InvalidInput(format!(
                "refusing copy: failed to obtain OS file identity for created temporary file '{}'",
                tmp_path.display()
            ))),
        };
    }

    let res = (|| -> DbResult<()> {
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
    })();
    StreamCopyOutcome {
        created: true,
        identity,
        result: res,
    }
}

/// Remove `path` ONLY if it is a non-symlink/non-reparse regular file matching `expected_id`.
/// Returns `Ok(true)` if removed or already gone, `Ok(false)` if identity could not be verified
/// (file preserved), or `Err(e)` if removal itself failed.
fn remove_file_if_same_identity(
    path: &Path,
    expected_id: Option<&FileIdentity>,
) -> std::io::Result<bool> {
    let Some(exp) = expected_id else {
        return Ok(false);
    };
    let actual = match FileIdentity::from_regular_non_reparse_path(path) {
        Ok(id) => id,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(e),
    };
    if actual.as_ref() != Some(exp) {
        return Ok(false);
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e),
    }
}

/// Returns `true` if `a` and `b` both exist and refer to the exact same underlying physical file
/// (including NTFS hard links, case-only aliases, junctions, symlinks, and Unix `(dev, ino)`
/// hard links) using OS file identity comparison (`same_file::is_same_file`).
pub(crate) fn is_same_physical_file(a: &Path, b: &Path) -> DbResult<bool> {
    if !a.try_exists()? || !b.try_exists()? {
        return Ok(false);
    }
    Ok(same_file::is_same_file(a, b)?)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PublishOutcome {
    Published,
    AlreadyExists,
}

/// Helper to remove `tmp` after publishing or detecting `AlreadyExists`, failing closed (never
/// silently ignoring removal failure or identity mismatch) so an uncleaned temp alias cannot
/// linger alongside a committed destination.
fn finalize_remove_owned_tmp(tmp: &OwnedTmpFile, expected_id: &FileIdentity) -> DbResult<()> {
    match remove_file_if_same_identity(&tmp.path, Some(expected_id)) {
        Ok(true) => Ok(()),
        Ok(false) => Err(DbError::InvalidInput(format!(
            "refusing to commit: temporary file '{}' identity changed before cleanup (preserved; uncleaned_tmp='{}')",
            tmp.path.display(),
            tmp.rel_path
        ))),
        Err(e) => Err(DbError::InvalidInput(format!(
            "refusing to commit: failed to remove temporary file '{}': {e} (uncleaned_tmp='{}')",
            tmp.path.display(),
            tmp.rel_path
        ))),
    }
}

/// Atomically publish `tmp` to `dst_path` WITHOUT EVER overwriting an existing destination.
///
/// - Verifies BEFORE publishing that `tmp.path` still refers to the exact physical file identity
///   created by this operation (`(dev, ino)` on Unix; `(volume_serial_number, file_index)` on
///   Windows). If replaced or unidentifiable, refuses immediately while preserving the foreign file.
/// - Prefers `fs::hard_link` (atomic & O(1) on NTFS/APFS/ext4/ZFS, fails with `AlreadyExists` if
///   `dst_path` exists) and confirms after linking that `dst_path` has the exact owned identity.
/// - Falls back to `OpenOptions::create_new(true)` only when `hard_link` is unsupported, opening
///   and re-verifying the owned `tmp` handle before copying.
/// - Never ignores failure or identity mismatch when removing the temporary name.
pub(crate) fn publish_tmp_exclusively(tmp: &OwnedTmpFile, dst_path: &Path) -> DbResult<PublishOutcome> {
    let Some(expected_id) = tmp.identity.as_ref() else {
        return Err(DbError::InvalidInput(format!(
            "refusing to publish temporary file '{}': missing recorded OS file identity",
            tmp.path.display()
        )));
    };
    let current_tmp_id = FileIdentity::from_regular_non_reparse_path(&tmp.path)?;
    if current_tmp_id.as_ref() != Some(expected_id) {
        return Err(DbError::InvalidInput(format!(
            "refusing to publish temporary file '{}': physical file identity changed before publish (foreign file preserved)",
            tmp.path.display()
        )));
    }

    match fs::hard_link(&tmp.path, dst_path) {
        Ok(()) => {
            let published_dst_id = FileIdentity::from_regular_non_reparse_path(dst_path)?;
            if published_dst_id.as_ref() != Some(expected_id) {
                return Err(DbError::InvalidInput(format!(
                    "refusing to commit: published destination '{}' does not match owned temporary file identity",
                    dst_path.display()
                )));
            }
            finalize_remove_owned_tmp(tmp, expected_id)?;
            Ok(PublishOutcome::Published)
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            finalize_remove_owned_tmp(tmp, expected_id)?;
            Ok(PublishOutcome::AlreadyExists)
        }
        Err(_) => {
            // Fallback for filesystems without hard_link support (e.g., FAT32/exFAT/some SMB):
            // open tmp and verify its handle identity first, then create_new(true) guarantees
            // OS-level refusal if dst_path appeared concurrently.
            let mut tmp_f = File::open(&tmp.path)?;
            if FileIdentity::from_file(&tmp_f).as_ref() != Some(expected_id) {
                return Err(DbError::InvalidInput(format!(
                    "refusing fallback publish of '{}': physical file identity changed before copy (foreign file preserved)",
                    tmp.path.display()
                )));
            }
            let mut dst_f = match OpenOptions::new().write(true).create_new(true).open(dst_path) {
                Ok(f) => f,
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    drop(tmp_f);
                    finalize_remove_owned_tmp(tmp, expected_id)?;
                    return Ok(PublishOutcome::AlreadyExists);
                }
                Err(e) => {
                    return Err(e.into());
                }
            };
            let dst_identity = FileIdentity::from_file(&dst_f);
            let copy_res = (|| -> std::io::Result<()> {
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
            drop(dst_f);
            drop(tmp_f);
            if let Err(e) = copy_res {
                let _ = remove_file_if_same_identity(dst_path, dst_identity.as_ref());
                return Err(e.into());
            }
            finalize_remove_owned_tmp(tmp, expected_id)?;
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

/// Record a DB-commit error message on a `verified` journal entry WITHOUT transitioning it out of
/// `verified` or deleting its `journal_pending` reference, so recovery (`D10b`) and migration
/// gates (`D11b`) continue tracking the incomplete operation after source removal.
pub(crate) fn record_commit_error_preserving_verified_pending(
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
    force_tmp_identity_none: bool,
}

// ---------------------------------------------------------------------------
// Database: Backup, Verify, Move
// ---------------------------------------------------------------------------

impl Database {
    /// Re-verify live host mount & volume identity mid-operation and confirm neither the mounted
    /// `root_path` nor the expected `volume_id` changed since operation start.
    ///
    /// Propagates `dry_run` so dry-run operations (e.g. `verify --dry-run`) NEVER write to
    /// `mount_probe` or any other table.
    pub(crate) fn reverify_expected_mount_live(
        &self,
        expected: &ExpectedMount,
        host_id: &str,
        policy: StoragePolicy,
        identity_req: IdentityRequirement,
        sealed: bool,
        dry_run: bool,
    ) -> DbResult<()> {
        let assess = self.verify_live_for_operation(
            &expected.storage_id,
            host_id,
            policy,
            identity_req,
            sealed,
            dry_run,
        )?;
        if assess.root_path.as_deref() != Some(expected.root_path.as_path()) {
            return Err(DbError::InvalidInput(format!(
                "refusing operation: storage '{}' mount root changed mid-operation on host '{host_id}' (expected '{}', got {:?})",
                expected.storage_id,
                expected.root_path.display(),
                assess.root_path
            )));
        }
        if assess.storage.volume_id.as_deref() != expected.expected_volume_id.as_deref() {
            return Err(DbError::InvalidInput(format!(
                "refusing operation: storage '{}' expected volume_id changed mid-operation (expected {:?}, got {:?})",
                expected.storage_id,
                expected.expected_volume_id,
                assess.storage.volume_id
            )));
        }
        Ok(())
    }

    /// Safely remove an owned temporary file ONLY after re-verifying that the destination mount
    /// still matches `dst_expected`, the path stays contained within the approved root without
    /// symlinks/reparse points, and the file still has the exact `FileIdentity` we created.
    ///
    /// Never deletes an unverified file (e.g., on a swapped volume). Returns `Some(note)` with
    /// the temp relative path whenever cleanup could not remove the file so the caller can record
    /// it in `journal_history.error_message` for later recovery.
    pub(crate) fn safe_cleanup_owned_tmp(
        &self,
        dst_expected: &ExpectedMount,
        host_id: &str,
        policy: StoragePolicy,
        identity_req: IdentityRequirement,
        sealed: bool,
        tmp: &OwnedTmpFile,
    ) -> Option<String> {
        if self
            .reverify_expected_mount_live(dst_expected, host_id, policy, identity_req, sealed, false)
            .is_err()
        {
            return Some(format!(
                "uncleaned_tmp='{}' (mount/volume changed; preserved to avoid deleting unrelated file)",
                tmp.rel_path
            ));
        }
        match ensure_path_contained_in_root(&dst_expected.root_path, &tmp.rel_path, false) {
            Ok(_) => {}
            Err(_) => {
                return Some(format!(
                    "uncleaned_tmp='{}' (path containment unverified; preserved)",
                    tmp.rel_path
                ));
            }
        }
        match remove_file_if_same_identity(&tmp.path, tmp.identity.as_ref()) {
            Ok(true) => None,
            Ok(false) => Some(format!(
                "uncleaned_tmp='{}' (file identity unverified; preserved)",
                tmp.rel_path
            )),
            Err(e) => Some(format!(
                "uncleaned_tmp='{}' (remove failed: {e})",
                tmp.rel_path
            )),
        }
    }

    // -----------------------------------------------------------------------
    // 1. Backup Candidates & Host-Verified Safe Backup
    // -----------------------------------------------------------------------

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

    /// Safely copy a single cataloged file to a host-verified Managed Backup destination.
    ///
    /// - Enforces D3a live mount + volume identity verification on BOTH source (`ReadSource`) and
    ///   destination (`BackupWrite`) before starting and right before writing/verifying.
    /// - Refuses `read_only`, `external`, `sealed`, `retired`, offline, or mismatched volumes.
    /// - Enforces destination free-space requirement before creating directories or writing files.
    /// - Never overwrites differing content and never mutates or deletes the source file.
    /// - `dry_run = true` performs identical live checks with ZERO DB or filesystem writes.
    pub fn backup_file(&self, req: &BackupFileRequest<'_>) -> DbResult<BackupFileOutcome> {
        self.backup_file_inner(req, &TransferTestHooks::default())
    }

    fn backup_file_inner(
        &self,
        req: &BackupFileRequest<'_>,
        hooks: &TransferTestHooks<'_>,
    ) -> DbResult<BackupFileOutcome> {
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
            StoragePolicy::ReadSource,
            req.identity_req,
            false,
            req.dry_run,
        )?;
        let dst_assess = self.verify_live_for_operation(
            req.dst_storage_id,
            req.host_id,
            StoragePolicy::BackupWrite,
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
        let src_expected = ExpectedMount {
            storage_id: src.storage_id.clone(),
            root_path: src_root.clone(),
            expected_volume_id: src_assess.storage.volume_id.clone(),
        };
        let dst_expected = ExpectedMount {
            storage_id: req.dst_storage_id.to_string(),
            root_path: dst_root.clone(),
            expected_volume_id: dst_assess.storage.volume_id.clone(),
        };

        // 2. Verify source file is contained in approved root (no symlinks/junctions) and matches catalog.
        let src_path = ensure_path_contained_in_root(&src_root, &src.rel_path, true)?;
        ensure_physical_path_not_aliased_to_retained(
            &self.conn,
            src_assess.storage.storage_key,
            &src.storage_id,
            &src_root,
            &src_path,
        )?;
        let (actual_src_size, actual_src_hash) = hash_file_with_algo(&src_path, src.hash_algo)?;
        if actual_src_size != src.byte_size || actual_src_hash != src.hash_hex {
            return Err(DbError::InvalidInput(format!(
                "refusing backup of file #{}: source content on disk ({}:{}) differs from catalog ({}:{})",
                src.file_id, actual_src_size, actual_src_hash, src.byte_size, src.hash_hex
            )));
        }

        // 3. Check catalog destination conflict, path containment, and destination existing path.
        check_dst_catalog_conflict(
            &self.conn,
            dst_sk,
            req.dst_storage_id,
            req.dst_rel_path,
            src.content_id,
            None,
        )?;
        let dst_path = ensure_path_contained_in_root(&dst_root, req.dst_rel_path, false)?;
        ensure_physical_path_not_aliased_to_retained(
            &self.conn,
            dst_sk,
            req.dst_storage_id,
            &dst_root,
            &dst_path,
        )?;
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
            return Ok(BackupFileOutcome {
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

        // 6. Re-verify live mounts & path containment right before mkdir/copy -> flush -> verify -> publish.
        let mut observed_actual_hash: Option<String> = None;
        let mut active_tmp: Option<OwnedTmpFile> = None;
        let copy_res = (|| -> DbResult<()> {
            self.reverify_expected_mount_live(
                &src_expected,
                req.host_id,
                StoragePolicy::ReadSource,
                req.identity_req,
                false,
                false,
            )?;
            self.reverify_expected_mount_live(
                &dst_expected,
                req.host_id,
                StoragePolicy::BackupWrite,
                req.identity_req,
                req.dst_sealed,
                false,
            )?;
            ensure_path_contained_in_root(&src_root, &src.rel_path, true)?;
            ensure_path_contained_in_root(&dst_root, req.dst_rel_path, false)?;

            if let Some(parent) = dst_path.parent() {
                fs::create_dir_all(parent)?;
            }
            ensure_path_contained_in_root(&dst_root, req.dst_rel_path, false)?;

            if !dst_path.try_exists()? {
                let tmp_name = format!(".wingpv-tmp-{}-{}", journal_id, Uuid::now_v7());
                let tmp_rel_path = make_tmp_rel_path(req.dst_rel_path, &tmp_name);
                let tmp_path = ensure_path_contained_in_root(&dst_root, &tmp_rel_path, false)?;
                let copy_out =
                    stream_copy_to_tmp(&src_path, &tmp_path, hooks.force_tmp_identity_none);
                if copy_out.created {
                    active_tmp = Some(OwnedTmpFile {
                        path: tmp_path.clone(),
                        rel_path: tmp_rel_path.clone(),
                        identity: copy_out.identity,
                    });
                }
                copy_out.result?;

                self.update_journal_state(journal_id, JournalState::Copied, None, None)?;

                if let Some(hook) = hooks.after_copied_before_verify {
                    hook(&tmp_path, &dst_root);
                }

                // Re-verify destination mount & volume identity before verifying tmp file.
                self.reverify_expected_mount_live(
                    &dst_expected,
                    req.host_id,
                    StoragePolicy::BackupWrite,
                    req.identity_req,
                    req.dst_sealed,
                    false,
                )?;
                ensure_path_contained_in_root(&dst_root, &tmp_rel_path, true)?;

                let (ver_size, ver_hash) = hash_file_with_algo(&tmp_path, src.hash_algo)?;
                observed_actual_hash = Some(ver_hash.clone());
                if ver_size != src.byte_size || ver_hash != src.hash_hex {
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
                self.reverify_expected_mount_live(
                    &dst_expected,
                    req.host_id,
                    StoragePolicy::BackupWrite,
                    req.identity_req,
                    req.dst_sealed,
                    false,
                )?;
                ensure_path_contained_in_root(&dst_root, req.dst_rel_path, false)?;
                ensure_path_contained_in_root(&dst_root, &tmp_rel_path, true)?;
                ensure_path_contained_in_root(&src_root, &src.rel_path, true)?;

                // Publish atomically WITHOUT ever overwriting an existing destination.
                let Some(tmp_for_pub) = active_tmp.clone() else {
                    return Err(DbError::InvalidInput(format!(
                        "refusing to publish '{}': missing active owned temporary file record",
                        dst_path.display()
                    )));
                };
                match publish_tmp_exclusively(&tmp_for_pub, &dst_path)? {
                    PublishOutcome::Published => {
                        active_tmp = None;
                    }
                    PublishOutcome::AlreadyExists => {
                        active_tmp = None;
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
                ensure_path_contained_in_root(&dst_root, req.dst_rel_path, true)?;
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
                    &dst_expected,
                    req.host_id,
                    StoragePolicy::BackupWrite,
                    req.identity_req,
                    req.dst_sealed,
                    false,
                )?;
                self.update_journal_state(
                    journal_id,
                    JournalState::Verified,
                    observed_actual_hash.as_deref(),
                    None,
                )?;
            } else {
                // Destination exists (or appeared concurrently after pre-check): MUST confirm it is
                // contained in root, is an independent physical file, AND re-measure its content!
                ensure_path_contained_in_root(&dst_root, req.dst_rel_path, true)?;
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
                    &dst_expected,
                    req.host_id,
                    StoragePolicy::BackupWrite,
                    req.identity_req,
                    req.dst_sealed,
                    false,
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
            let mut err_msg = err.to_string();
            if let Some(ref tmp) = active_tmp {
                if let Some(cleanup_note) = self.safe_cleanup_owned_tmp(
                    &dst_expected,
                    req.host_id,
                    StoragePolicy::BackupWrite,
                    req.identity_req,
                    req.dst_sealed,
                    tmp,
                ) {
                    err_msg = format!("{err_msg}; {cleanup_note}");
                }
            }
            let _ = self.update_journal_state(
                journal_id,
                JournalState::Failed,
                observed_actual_hash.as_deref(),
                Some(&err_msg),
            );
            return Err(err);
        }

        // 7. Register backup copy in `files` and commit journal atomically using D10a transition rules.
        let now = now_utc_ns()?;
        let (file_name, file_stem, ext) = split_rel_path_parts(req.dst_rel_path);
        let commit_res = (|| -> DbResult<i64> {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            ensure_journal_verified_pending_in_tx(&tx, journal_id, Some(src.file_id))?;
            ensure_path_not_reserved_by_retained(&tx, dst_sk, req.dst_storage_id, req.dst_rel_path)?;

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

            transition_journal_state_in_tx(
                &tx,
                journal_id,
                JournalState::Committed,
                observed_actual_hash.as_deref(),
                None,
                now,
            )?;
            bump_catalog_generation(&tx)?;
            tx.commit()?;
            Ok(dst_file_id)
        })();

        match commit_res {
            Ok(dst_file_id) => Ok(BackupFileOutcome {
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
    pub fn select_storage_verify_candidates(
        &self,
        storage_id: &str,
        path_prefix: Option<&str>,
        older_than_ns: Option<i64>,
        limit: Option<usize>,
    ) -> DbResult<Vec<StorageVerifyCandidateRow>> {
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
        req: &VerifyStorageRequest<'_>,
    ) -> DbResult<VerifyReport> {
        self.verify_storage_files_inner(req, None)
    }

    fn verify_storage_files_inner(
        &self,
        req: &VerifyStorageRequest<'_>,
        before_file_hook: Option<VerifyFileHook<'_>>,
    ) -> DbResult<VerifyReport> {
        #[derive(Debug, Clone)]
        struct VerifyCandidateSnapshot {
            file_id: i64,
            storage_key: i64,
            rel_path: String,
            content_id: i64,
            byte_size: u64,
            mtime_ns: i64,
            updated_at: i64,
            hash_algo: HashAlgorithm,
            expected_hash: String,
        }

        enum VerifyItemOutcome {
            Ok(VerifyCandidateSnapshot),
            Missing(VerifyCandidateSnapshot, VerifyAnomaly),
            Corrupted(VerifyCandidateSnapshot, VerifyAnomaly),
        }

        fn is_candidate_unchanged(
            conn: &rusqlite::Connection,
            item: &VerifyCandidateSnapshot,
        ) -> DbResult<bool> {
            let ok: bool = conn.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM files
                    WHERE id = ?1
                      AND storage_key = ?2
                      AND rel_path = ?3
                      AND content_id = ?4
                      AND byte_size = ?5
                      AND mtime_ns = ?6
                      AND updated_at = ?7
                      AND presence = 'present'
                      AND role NOT IN ('deleted', 'trashed', 'quarantined')
                 )",
                params![
                    item.file_id,
                    item.storage_key,
                    item.rel_path,
                    item.content_id,
                    item.byte_size as i64,
                    item.mtime_ns,
                    item.updated_at,
                ],
                |r| r.get(0),
            )?;
            Ok(ok)
        }

        // 1. Live host-scoped authorization BEFORE reading or mutating anything.
        let assess = self.verify_live_for_operation(
            req.storage_id,
            req.host_id,
            StoragePolicy::ReadSource,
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
        let sk = assess.storage.storage_key;
        let expected_mount = ExpectedMount {
            storage_id: req.storage_id.to_string(),
            root_path: root.clone(),
            expected_volume_id: assess.storage.volume_id.clone(),
        };

        // Capture full candidate snapshot including `storage_key`, `content_id`, `byte_size`,
        // `mtime_ns`, and `updated_at` so concurrent moves or rescan replacements are detected.
        let mut sql = String::from(
            "SELECT f.id, f.storage_key, f.rel_path, f.content_id,
                    f.byte_size, f.mtime_ns, f.updated_at, c.hash_algo, c.hash_hex
             FROM files f
             JOIN contents c ON c.id = f.content_id
             WHERE f.storage_key = ?
               AND f.presence = 'present'
               AND f.content_id IS NOT NULL
               AND f.role NOT IN ('deleted', 'trashed', 'quarantined')",
        );
        let mut binds: Vec<rusqlite::types::Value> = vec![sk.into()];
        if let Some(raw_prefix) = req.path_prefix {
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
        if let Some(cutoff) = req.older_than_ns {
            sql.push_str(" AND (f.last_verified_at IS NULL OR f.last_verified_at < ?)");
            binds.push(cutoff.into());
        }
        sql.push_str(
            " ORDER BY CASE WHEN f.last_verified_at IS NULL THEN 0 ELSE 1 END,
                       f.last_verified_at ASC, f.id ASC",
        );
        if let Some(lim) = req.limit {
            if lim > 0 {
                sql.push_str(" LIMIT ?");
                binds.push((lim as i64).into());
            }
        }
        let mut candidates = Vec::new();
        {
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(binds), |r| {
                Ok(VerifyCandidateSnapshot {
                    file_id: r.get(0)?,
                    storage_key: r.get(1)?,
                    rel_path: r.get(2)?,
                    content_id: r.get(3)?,
                    byte_size: r.get::<_, i64>(4)?.max(0) as u64,
                    mtime_ns: r.get(5)?,
                    updated_at: r.get(6)?,
                    hash_algo: parse_hash_algo(&r.get::<_, String>(7)?),
                    expected_hash: r.get(8)?,
                })
            })?;
            for row in rows {
                candidates.push(row?);
            }
        }

        let mut outcomes: Vec<VerifyItemOutcome> = Vec::with_capacity(candidates.len());

        for (idx, item) in candidates.iter().enumerate() {
            if let Some(hook) = before_file_hook {
                hook(idx, &root);
            }

            // Re-verify live mount & expected root/volume right before checking each file so
            // mid-run disconnects, root changes, or volume swaps NEVER produce false anomalies!
            self.reverify_expected_mount_live(
                &expected_mount,
                req.host_id,
                StoragePolicy::ReadSource,
                req.identity_req,
                false,
                req.dry_run,
            )?;

            // Discard stale candidate immediately if it already moved or was replaced in catalog.
            if !is_candidate_unchanged(&self.conn, item)? {
                continue;
            }

            // Validate DB-sourced rel_path and ensure no symlink/reparse escape outside approved root.
            let full_path = ensure_path_contained_in_root(&root, &item.rel_path, false)?;
            let exists = match full_path.try_exists() {
                Ok(v) => v,
                Err(io_err) => {
                    self.reverify_expected_mount_live(
                        &expected_mount,
                        req.host_id,
                        StoragePolicy::ReadSource,
                        req.identity_req,
                        false,
                        req.dry_run,
                    )?;
                    return Err(io_err.into());
                }
            };

            if !exists {
                // Double-check storage root & volume are STILL unchanged before classifying `missing`.
                self.reverify_expected_mount_live(
                    &expected_mount,
                    req.host_id,
                    StoragePolicy::ReadSource,
                    req.identity_req,
                    false,
                    req.dry_run,
                )?;
                outcomes.push(VerifyItemOutcome::Missing(
                    item.clone(),
                    VerifyAnomaly {
                        file_id: item.file_id,
                        rel_path: item.rel_path.clone(),
                        kind: "missing".to_string(),
                        expected_hash: item.expected_hash.clone(),
                        actual_hash: None,
                        expected_size: item.byte_size,
                        actual_size: None,
                    },
                ));
                continue;
            }

            let (actual_size, actual_hash) = match hash_file_with_algo(&full_path, item.hash_algo) {
                Ok(v) => v,
                Err(hash_err) => {
                    self.reverify_expected_mount_live(
                        &expected_mount,
                        req.host_id,
                        StoragePolicy::ReadSource,
                        req.identity_req,
                        false,
                        req.dry_run,
                    )?;
                    return Err(hash_err);
                }
            };

            if actual_size == item.byte_size && actual_hash == item.expected_hash {
                outcomes.push(VerifyItemOutcome::Ok(item.clone()));
            } else {
                // Re-check storage root & volume before classifying `corrupted` (e.g., drive swapped mid-read).
                self.reverify_expected_mount_live(
                    &expected_mount,
                    req.host_id,
                    StoragePolicy::ReadSource,
                    req.identity_req,
                    false,
                    req.dry_run,
                )?;
                outcomes.push(VerifyItemOutcome::Corrupted(
                    item.clone(),
                    VerifyAnomaly {
                        file_id: item.file_id,
                        rel_path: item.rel_path.clone(),
                        kind: "corrupted".to_string(),
                        expected_hash: item.expected_hash.clone(),
                        actual_hash: Some(actual_hash),
                        expected_size: item.byte_size,
                        actual_size: Some(actual_size),
                    },
                ));
            }
        }

        let mut report = VerifyReport {
            dry_run: req.dry_run,
            checked: 0,
            verified_ok: 0,
            missing: 0,
            corrupted: 0,
            anomalies: Vec::new(),
        };

        if outcomes.is_empty() {
            return Ok(report);
        }

        if req.dry_run {
            // Read-only staleness check: discard outcomes whose catalog row changed mid-run.
            for outcome in outcomes {
                match outcome {
                    VerifyItemOutcome::Ok(item) => {
                        if is_candidate_unchanged(&self.conn, &item)? {
                            report.checked += 1;
                            report.verified_ok += 1;
                        }
                    }
                    VerifyItemOutcome::Missing(item, anomaly) => {
                        if is_candidate_unchanged(&self.conn, &item)? {
                            report.checked += 1;
                            report.missing += 1;
                            report.anomalies.push(anomaly);
                        }
                    }
                    VerifyItemOutcome::Corrupted(item, anomaly) => {
                        if is_candidate_unchanged(&self.conn, &item)? {
                            report.checked += 1;
                            report.corrupted += 1;
                            report.anomalies.push(anomaly);
                        }
                    }
                }
            }
            return Ok(report);
        }

        let now = now_utc_ns()?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let mut mutated_presence = false;
        {
            let mut ok_stmt = tx.prepare_cached(
                "UPDATE files
                 SET last_verified_at = ?1, last_seen_at = ?1, updated_at = ?1
                 WHERE id = ?2
                   AND storage_key = ?3
                   AND rel_path = ?4
                   AND content_id = ?5
                   AND byte_size = ?6
                   AND mtime_ns = ?7
                   AND updated_at = ?8
                   AND presence = 'present'
                   AND role NOT IN ('deleted', 'trashed', 'quarantined')",
            )?;
            let mut missing_stmt = tx.prepare_cached(
                "UPDATE files
                 SET presence = 'missing', updated_at = ?1
                 WHERE id = ?2
                   AND storage_key = ?3
                   AND rel_path = ?4
                   AND content_id = ?5
                   AND byte_size = ?6
                   AND mtime_ns = ?7
                   AND updated_at = ?8
                   AND presence = 'present'
                   AND role NOT IN ('deleted', 'trashed', 'quarantined')",
            )?;
            let mut corrupted_stmt = tx.prepare_cached(
                "UPDATE files
                 SET presence = 'corrupted', updated_at = ?1
                 WHERE id = ?2
                   AND storage_key = ?3
                   AND rel_path = ?4
                   AND content_id = ?5
                   AND byte_size = ?6
                   AND mtime_ns = ?7
                   AND updated_at = ?8
                   AND presence = 'present'
                   AND role NOT IN ('deleted', 'trashed', 'quarantined')",
            )?;

            for outcome in outcomes {
                match outcome {
                    VerifyItemOutcome::Ok(item) => {
                        let affected = ok_stmt.execute(params![
                            now,
                            item.file_id,
                            item.storage_key,
                            item.rel_path,
                            item.content_id,
                            item.byte_size as i64,
                            item.mtime_ns,
                            item.updated_at,
                        ])?;
                        if affected == 1 {
                            report.checked += 1;
                            report.verified_ok += 1;
                        }
                    }
                    VerifyItemOutcome::Missing(item, anomaly) => {
                        let accepted = if req.mark_anomalies {
                            let affected = missing_stmt.execute(params![
                                now,
                                item.file_id,
                                item.storage_key,
                                item.rel_path,
                                item.content_id,
                                item.byte_size as i64,
                                item.mtime_ns,
                                item.updated_at,
                            ])?;
                            mutated_presence |= affected == 1;
                            affected == 1
                        } else {
                            is_candidate_unchanged(&tx, &item)?
                        };
                        if accepted {
                            report.checked += 1;
                            report.missing += 1;
                            report.anomalies.push(anomaly);
                        }
                    }
                    VerifyItemOutcome::Corrupted(item, anomaly) => {
                        let accepted = if req.mark_anomalies {
                            let affected = corrupted_stmt.execute(params![
                                now,
                                item.file_id,
                                item.storage_key,
                                item.rel_path,
                                item.content_id,
                                item.byte_size as i64,
                                item.mtime_ns,
                                item.updated_at,
                            ])?;
                            mutated_presence |= affected == 1;
                            affected == 1
                        } else {
                            is_candidate_unchanged(&tx, &item)?
                        };
                        if accepted {
                            report.checked += 1;
                            report.corrupted += 1;
                            report.anomalies.push(anomaly);
                        }
                    }
                }
            }
        }
        if mutated_presence {
            bump_catalog_generation(&tx)?;
        }
        tx.commit()?;

        Ok(report)
    }

    // -----------------------------------------------------------------------
    // 3. Host-Verified Safe Tier Move (Preserves Asset ID & Originals)
    // -----------------------------------------------------------------------

    /// Safely move a single cataloged file between writable Hot/Warm/Archive storages (`TierMove`).
    ///
    /// - Enforces D3a live mount + volume identity verification on BOTH source and destination
    ///   (`StoragePolicy::TierMove`) before starting, right before copying, after copying, and
    ///   right before removing the source file.
    /// - Refuses `read_only`, `external`, `backup`, `inbox`, `quarantine`, `retired`, offline, or
    ///   mismatched volumes.
    /// - Enforces destination free-space requirement (`file_size + min_free_bytes`).
    /// - Never deletes the source file unless the destination is written, flushed, hash-verified,
    ///   and journaled (`Verified`), and both mounts remain online & verified.
    /// - Preserves `Asset ID`, `public_id`, `content_id`, ratings, and tags.
    /// - `dry_run = true` performs identical live checks with ZERO DB or filesystem writes.
    pub fn move_file(&self, req: &MoveFileRequest<'_>) -> DbResult<MoveFileOutcome> {
        self.move_file_inner(req, &TransferTestHooks::default())
    }

    fn move_file_inner(
        &self,
        req: &MoveFileRequest<'_>,
        hooks: &TransferTestHooks<'_>,
    ) -> DbResult<MoveFileOutcome> {
        validate_safe_rel_path(req.dst_rel_path)?;
        let src = load_source_file_meta(&self.conn, req.file_id)?;

        if src.storage_id == req.dst_storage_id
            && rel_paths_case_eq(&src.rel_path, req.dst_rel_path)
        {
            return Err(DbError::InvalidInput(format!(
                "refusing self-move to identical/case-aliased location '{}:{}' -> '{}:{}'",
                src.storage_id, src.rel_path, req.dst_storage_id, req.dst_rel_path
            )));
        }

        // Refuse moving a file whose source path is reserved by an active retained entry (double-registered catalog).
        let src_sk_pre = resolve_storage_key(&self.conn, &src.storage_id)?;
        ensure_path_not_reserved_by_retained(&self.conn, src_sk_pre, &src.storage_id, &src.rel_path)?;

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
            StoragePolicy::TierMove,
            req.identity_req,
            false,
            req.dry_run,
        )?;
        let dst_assess = self.verify_live_for_operation(
            req.dst_storage_id,
            req.host_id,
            StoragePolicy::TierMove,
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
        let src_expected = ExpectedMount {
            storage_id: src.storage_id.clone(),
            root_path: src_root.clone(),
            expected_volume_id: src_assess.storage.volume_id.clone(),
        };
        let dst_expected = ExpectedMount {
            storage_id: req.dst_storage_id.to_string(),
            root_path: dst_root.clone(),
            expected_volume_id: dst_assess.storage.volume_id.clone(),
        };

        // 2. Verify source file is contained in approved root (no symlinks/junctions) and matches catalog.
        let src_path = ensure_path_contained_in_root(&src_root, &src.rel_path, true)?;
        ensure_physical_path_not_aliased_to_retained(
            &self.conn,
            src_assess.storage.storage_key,
            &src.storage_id,
            &src_root,
            &src_path,
        )?;
        let (actual_src_size, actual_src_hash) = hash_file_with_algo(&src_path, src.hash_algo)?;
        if actual_src_size != src.byte_size || actual_src_hash != src.hash_hex {
            return Err(DbError::InvalidInput(format!(
                "refusing move of file #{}: source content on disk ({}:{}) differs from catalog ({}:{})",
                src.file_id, actual_src_size, actual_src_hash, src.byte_size, src.hash_hex
            )));
        }

        // 3. Check catalog destination conflict, path containment, same-physical-file aliasing, and existing path.
        check_dst_catalog_conflict(
            &self.conn,
            dst_sk,
            req.dst_storage_id,
            req.dst_rel_path,
            src.content_id,
            Some(src.file_id),
        )?;
        let dst_path = ensure_path_contained_in_root(&dst_root, req.dst_rel_path, false)?;
        ensure_physical_path_not_aliased_to_retained(
            &self.conn,
            dst_sk,
            req.dst_storage_id,
            &dst_root,
            &dst_path,
        )?;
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
            return Ok(MoveFileOutcome {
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

        // 6. Re-verify live mounts & path containment right before mkdir/copy -> flush -> verify -> publish.
        let mut observed_actual_hash: Option<String> = None;
        let mut active_tmp: Option<OwnedTmpFile> = None;
        let copy_and_verify_res = (|| -> DbResult<()> {
            self.reverify_expected_mount_live(
                &src_expected,
                req.host_id,
                StoragePolicy::TierMove,
                req.identity_req,
                false,
                false,
            )?;
            self.reverify_expected_mount_live(
                &dst_expected,
                req.host_id,
                StoragePolicy::TierMove,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&src_root, &src.rel_path, true)?;
            ensure_path_contained_in_root(&dst_root, req.dst_rel_path, false)?;

            if let Some(parent) = dst_path.parent() {
                fs::create_dir_all(parent)?;
            }
            ensure_path_contained_in_root(&dst_root, req.dst_rel_path, false)?;

            if !dst_path.try_exists()? {
                let tmp_name = format!(".wingpv-tmp-{}-{}", journal_id, Uuid::now_v7());
                let tmp_rel_path = make_tmp_rel_path(req.dst_rel_path, &tmp_name);
                let tmp_path = ensure_path_contained_in_root(&dst_root, &tmp_rel_path, false)?;
                let copy_out =
                    stream_copy_to_tmp(&src_path, &tmp_path, hooks.force_tmp_identity_none);
                if copy_out.created {
                    active_tmp = Some(OwnedTmpFile {
                        path: tmp_path.clone(),
                        rel_path: tmp_rel_path.clone(),
                        identity: copy_out.identity,
                    });
                }
                copy_out.result?;

                self.update_journal_state(journal_id, JournalState::Copied, None, None)?;

                if let Some(hook) = hooks.after_copied_before_verify {
                    hook(&tmp_path, &dst_root);
                }

                // Re-verify destination mount & volume identity before verifying tmp file.
                self.reverify_expected_mount_live(
                    &dst_expected,
                    req.host_id,
                    StoragePolicy::TierMove,
                    req.identity_req,
                    false,
                    false,
                )?;
                ensure_path_contained_in_root(&dst_root, &tmp_rel_path, true)?;

                let (ver_size, ver_hash) = hash_file_with_algo(&tmp_path, src.hash_algo)?;
                observed_actual_hash = Some(ver_hash.clone());
                if ver_size != src.byte_size || ver_hash != src.hash_hex {
                    return Err(DbError::InvalidInput(format!(
                        "move verification hash mismatch (source preserved): expected {}:{}, got {}:{}",
                        src.byte_size, src.hash_hex, ver_size, ver_hash
                    )));
                }

                if let Some(hook) = hooks.after_verify_before_publish {
                    hook(&tmp_path, &dst_path);
                }

                // Re-verify destination mount & volume identity RIGHT BEFORE publish!
                self.reverify_expected_mount_live(
                    &dst_expected,
                    req.host_id,
                    StoragePolicy::TierMove,
                    req.identity_req,
                    false,
                    false,
                )?;
                ensure_path_contained_in_root(&dst_root, req.dst_rel_path, false)?;
                ensure_path_contained_in_root(&dst_root, &tmp_rel_path, true)?;
                ensure_path_contained_in_root(&src_root, &src.rel_path, true)?;

                // Publish atomically WITHOUT ever overwriting an existing destination.
                let Some(tmp_for_pub) = active_tmp.clone() else {
                    return Err(DbError::InvalidInput(format!(
                        "refusing to publish '{}': missing active owned temporary file record",
                        dst_path.display()
                    )));
                };
                match publish_tmp_exclusively(&tmp_for_pub, &dst_path)? {
                    PublishOutcome::Published => {
                        active_tmp = None;
                    }
                    PublishOutcome::AlreadyExists => {
                        active_tmp = None;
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
                ensure_path_contained_in_root(&dst_root, req.dst_rel_path, true)?;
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
                ensure_path_contained_in_root(&dst_root, req.dst_rel_path, true)?;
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
                &dst_expected,
                req.host_id,
                StoragePolicy::TierMove,
                req.identity_req,
                false,
                false,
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

            // 7. Re-verify BOTH expected mounts/roots/volumes, path containment, distinct physical
            //    files, and source/destination integrity right before acquiring the commit lock
            //    and removing source!
            self.reverify_expected_mount_live(
                &dst_expected,
                req.host_id,
                StoragePolicy::TierMove,
                req.identity_req,
                false,
                false,
            )?;
            self.reverify_expected_mount_live(
                &src_expected,
                req.host_id,
                StoragePolicy::TierMove,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&dst_root, req.dst_rel_path, true)?;
            ensure_path_contained_in_root(&src_root, &src.rel_path, true)?;
            if is_same_physical_file(&src_path, &dst_path)? {
                return Err(DbError::InvalidInput(format!(
                    "refusing source removal: source '{}' and destination '{}' refer to the same physical file",
                    src_path.display(),
                    dst_path.display()
                )));
            }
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
            Ok(())
        })();

        if let Err(err) = copy_and_verify_res {
            let mut err_msg = err.to_string();
            if let Some(ref tmp) = active_tmp {
                if let Some(cleanup_note) = self.safe_cleanup_owned_tmp(
                    &dst_expected,
                    req.host_id,
                    StoragePolicy::TierMove,
                    req.identity_req,
                    false,
                    tmp,
                ) {
                    err_msg = format!("{err_msg}; {cleanup_note}");
                }
            }
            let _ = self.update_journal_state(
                journal_id,
                JournalState::Failed,
                observed_actual_hash.as_deref(),
                Some(&err_msg),
            );
            return Err(err);
        }

        // 8. Under a single IMMEDIATE write transaction (preventing any concurrent terminal
        //    transition or catalog conflict from intervening), confirm journal ownership
        //    (`verified` + `journal_pending`), remove source, transition journal via D10a rules
        //    (including same-content auto-resolve), and update `files` atomically.
        let now = now_utc_ns()?;
        let (file_name, file_stem, ext) = split_rel_path_parts(req.dst_rel_path);
        let mut src_removed = false;
        let commit_res = (|| -> DbResult<i64> {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            ensure_journal_verified_pending_in_tx(&tx, journal_id, Some(src.file_id))?;
            ensure_path_not_reserved_by_retained(
                &tx,
                src_assess.storage.storage_key,
                &src.storage_id,
                &src.rel_path,
            )?;
            ensure_path_not_reserved_by_retained(&tx, dst_sk, req.dst_storage_id, req.dst_rel_path)?;
            check_dst_catalog_conflict(
                &tx,
                dst_sk,
                req.dst_storage_id,
                req.dst_rel_path,
                src.content_id,
                Some(src.file_id),
            )?;

            // Destination is written, flushed, verified, and journaled (`Verified`) and we hold
            // the write lock with verified pending ownership — now safe to remove source.
            fs::remove_file(&src_path)?;
            src_removed = true;

            if let Some(hook) = hooks.after_remove_src_before_db_commit {
                hook(&src_root, &dst_root);
            }

            // Transition journal to Committed & remove journal_pending FIRST in the same tx so
            // if we delete the old `files` row (when destination already had a catalog row for
            // the same content), FK is satisfied while enforcing full D10a rules + auto-resolve.
            transition_journal_state_in_tx(
                &tx,
                journal_id,
                JournalState::Committed,
                observed_actual_hash.as_deref(),
                None,
                now,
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

            bump_catalog_generation(&tx)?;
            tx.commit()?;
            Ok(resulting_file_id)
        })();

        match commit_res {
            Ok(resulting_file_id) => Ok(MoveFileOutcome {
                dry_run: false,
                asset_id: src.asset_id,
                resulting_file_id,
                journal_id: Some(journal_id),
                hash_algo: src.hash_algo,
                hash_hex: src.hash_hex,
                byte_size: src.byte_size,
            }),
            Err(err) => {
                if src_removed {
                    // Source has ALREADY been removed after verified copy; MUST keep journal in
                    // `verified` state with its live `journal_pending` reference intact so D10b
                    // recovery and D11b migration gates continue tracking this incomplete move!
                    record_commit_error_preserving_verified_pending(
                        &self.conn,
                        journal_id,
                        observed_actual_hash.as_deref(),
                        &err.to_string(),
                    );
                } else {
                    // Failed BEFORE removing source (e.g., concurrent terminal transition or DB
                    // conflict): attempt Failed transition (no-op if already terminal).
                    let _ = self.update_journal_state(
                        journal_id,
                        JournalState::Failed,
                        observed_actual_hash.as_deref(),
                        Some(&err.to_string()),
                    );
                }
                Err(err)
            }
        }
    }
}

#[cfg(test)]
mod tests;
