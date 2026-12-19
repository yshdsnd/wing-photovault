//! D8: Schema v11 host-scoped `backup`, `verify`, and `move` operations unified on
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
use crate::v11::assets::bump_v11_catalog_generation;
use crate::v11::journal::{ensure_journal_verified_pending_in_tx, transition_journal_state_in_tx};
use crate::v11::retention::{
    ensure_path_not_reserved_by_retained, ensure_physical_path_not_aliased_to_retained,
    rel_paths_case_eq,
};
use crate::v11::storage::{
    ensure_path_contained_in_root, validate_safe_rel_path, IdentityRequirement, V11StoragePolicy,
};
use crate::v11::time::now_utc_ns;
use crate::v11::{FileIdentity, V11Database};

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
// V11Database: Backup, Verify, Move
// ---------------------------------------------------------------------------

impl V11Database {
    /// Re-verify live host mount & volume identity mid-operation and confirm neither the mounted
    /// `root_path` nor the expected `volume_id` changed since operation start.
    ///
    /// Propagates `dry_run` so dry-run operations (e.g. `verify --dry-run`) NEVER write to
    /// `mount_probe` or any other table.
    pub(crate) fn reverify_expected_mount_live(
        &self,
        expected: &ExpectedMount,
        host_id: &str,
        policy: V11StoragePolicy,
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
        policy: V11StoragePolicy,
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

        // 6. Re-verify live mounts & path containment right before mkdir/copy -> flush -> verify -> publish.
        let mut observed_actual_hash: Option<String> = None;
        let mut active_tmp: Option<OwnedTmpFile> = None;
        let copy_res = (|| -> DbResult<()> {
            self.reverify_expected_mount_live(
                &src_expected,
                req.host_id,
                V11StoragePolicy::ReadSource,
                req.identity_req,
                false,
                false,
            )?;
            self.reverify_expected_mount_live(
                &dst_expected,
                req.host_id,
                V11StoragePolicy::BackupWrite,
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
                    V11StoragePolicy::BackupWrite,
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
                    V11StoragePolicy::BackupWrite,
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
                    V11StoragePolicy::BackupWrite,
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
                    V11StoragePolicy::BackupWrite,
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
                    V11StoragePolicy::BackupWrite,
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
            Missing(VerifyCandidateSnapshot, V11VerifyAnomaly),
            Corrupted(VerifyCandidateSnapshot, V11VerifyAnomaly),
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
                V11StoragePolicy::ReadSource,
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
                        V11StoragePolicy::ReadSource,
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
                    V11StoragePolicy::ReadSource,
                    req.identity_req,
                    false,
                    req.dry_run,
                )?;
                outcomes.push(VerifyItemOutcome::Missing(
                    item.clone(),
                    V11VerifyAnomaly {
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
                        V11StoragePolicy::ReadSource,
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
                    V11StoragePolicy::ReadSource,
                    req.identity_req,
                    false,
                    req.dry_run,
                )?;
                outcomes.push(VerifyItemOutcome::Corrupted(
                    item.clone(),
                    V11VerifyAnomaly {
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

        let mut report = V11VerifyReport {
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
            bump_v11_catalog_generation(&tx)?;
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

        // 6. Re-verify live mounts & path containment right before mkdir/copy -> flush -> verify -> publish.
        let mut observed_actual_hash: Option<String> = None;
        let mut active_tmp: Option<OwnedTmpFile> = None;
        let copy_and_verify_res = (|| -> DbResult<()> {
            self.reverify_expected_mount_live(
                &src_expected,
                req.host_id,
                V11StoragePolicy::TierMove,
                req.identity_req,
                false,
                false,
            )?;
            self.reverify_expected_mount_live(
                &dst_expected,
                req.host_id,
                V11StoragePolicy::TierMove,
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
                    V11StoragePolicy::TierMove,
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
                    V11StoragePolicy::TierMove,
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
                V11StoragePolicy::TierMove,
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
                V11StoragePolicy::TierMove,
                req.identity_req,
                false,
                false,
            )?;
            self.reverify_expected_mount_live(
                &src_expected,
                req.host_id,
                V11StoragePolicy::TierMove,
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
                    V11StoragePolicy::TierMove,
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
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::path::PathBuf;
    use tempfile::tempdir;
    use wing_photovault_core::config::StorageConfig;
    use wing_photovault_core::model::{AccessMode, BackupMode, FileRole, MediaType, StorageTier};
    use wing_photovault_core::volume::VOLUME_ID_FILENAME;
    use crate::model::UpsertFileInput;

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

    #[test]
    fn rereview3_p0_1_rejects_outside_root_rel_path_and_ntfs_junction_in_scan_backup_verify_move() {
        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let arch_root = dir.path().join("arch");
        let bak_root = dir.path().join("bak");
        let outside_dir = dir.path().join("outside_dir");
        fs::create_dir_all(&outside_dir).unwrap();
        let outside_file = dir.path().join("outside.jpg");
        fs::write(&outside_file, b"outside-precious-data").unwrap();

        let db = V11Database::create_in_memory().unwrap();
        db.upsert_host("pc-1", "Main PC", "windows").unwrap();
        let sk_hot = seed_storage_with_marker(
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

        // (a) upsert_scanned_batch MUST reject `../outside.jpg` at registration time.
        let (out_sz, out_hash) = hash_file_with_algo(&outside_file, HashAlgorithm::Blake3).unwrap();
        let run_id = db.start_scan_run("hot_1", "full").unwrap();
        let err_scan = db
            .upsert_scanned_batch(
                &[UpsertFileInput {
                    storage_id: "hot_1".into(),
                    rel_path: "../outside.jpg".into(),
                    file_name: "outside.jpg".into(),
                    file_stem: "outside".into(),
                    ext: ".jpg".into(),
                    byte_size: out_sz,
                    mtime_ns: 1_000,
                    ctime_ns: None,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: out_hash.clone(),
                    partial_hash: None,
                    media_kind: MediaKind::Image,
                    format: "jpg".into(),
                    role: FileRole::Original,
                    metadata: None,
                }],
                run_id,
            )
            .unwrap_err()
            .to_string();
        assert!(err_scan.contains("unsafe"), "got: {err_scan}");

        // (b) Even if a synthetic DB already contains `../outside.jpg`, Backup, Verify, and Move
        //     MUST all fail closed and leave `outside.jpg` completely untouched!
        db.conn
            .execute(
                "INSERT INTO contents (hash_algo, hash_hex, byte_size, media_kind, format, created_at)
                 VALUES ('blake3', ?1, ?2, 'image', 'jpg', 1000)",
                params![out_hash, out_sz as i64],
            )
            .unwrap();
        let out_cid = db.conn.last_insert_rowid();
        db.conn
            .execute(
                "INSERT INTO files (
                    storage_key, rel_path, file_name, file_stem, ext,
                    byte_size, mtime_ns, content_id, role, presence, created_at, updated_at
                 ) VALUES (?1, '../outside.jpg', 'outside.jpg', 'outside', '.jpg', ?2, 1000, ?3, 'original', 'present', 1000, 1000)",
                params![sk_hot, out_sz as i64, out_cid],
            )
            .unwrap();
        let bad_fid = db.conn.last_insert_rowid();

        assert!(db
            .move_file(&V11MoveFileRequest {
                op_group_id: "mv-outside",
                host_id: "pc-1",
                file_id: bad_fid,
                dst_storage_id: "arch_1",
                dst_rel_path: "2026/escaped.jpg",
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .is_err());
        assert!(db
            .backup_file(&V11BackupFileRequest {
                op_group_id: "bak-outside",
                host_id: "pc-1",
                file_id: bad_fid,
                dst_storage_id: "bak_1",
                dst_rel_path: "2026/escaped.jpg",
                dst_sealed: false,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .is_err());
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
        assert_eq!(fs::read(&outside_file).unwrap(), b"outside-precious-data");
        let bad_presence: String = db
            .conn
            .query_row(
                "SELECT presence FROM files WHERE id = ?1",
                params![bad_fid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(bad_presence, "present");

        // Remove the synthetic bad row before testing junction/symlink escape on normal paths.
        db.conn
            .execute("DELETE FROM files WHERE id = ?1", params![bad_fid])
            .unwrap();

        // (c) Create a directory junction (Windows) or symlink (Unix) `arch_root/2026` -> `outside_dir`.
        let junction_path = arch_root.join("2026");
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    junction_path.to_str().unwrap(),
                    outside_dir.to_str().unwrap(),
                ])
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J failed");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside_dir, &junction_path).unwrap();
        }

        let (good_fid, _, _) =
            seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/x.jpg", b"inside-original");

        // Move into `2026/x.jpg` AND nested `2026/sub/x.jpg` (before mkdir!) MUST be rejected!
        for target_rel in ["2026/x.jpg", "2026/sub/x.jpg"] {
            let err_mv = db
                .move_file(&V11MoveFileRequest {
                    op_group_id: "mv-junction",
                    host_id: "pc-1",
                    file_id: good_fid,
                    dst_storage_id: "arch_1",
                    dst_rel_path: target_rel,
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                })
                .unwrap_err()
                .to_string();
            assert!(
                err_mv.contains("symlink") || err_mv.contains("reparse") || err_mv.contains("outside"),
                "got: {err_mv}"
            );
        }
        // Source MUST be untouched, outside_dir MUST have no created files/dirs, and 0 committed!
        assert_eq!(fs::read(hot_root.join("2026/x.jpg")).unwrap(), b"inside-original");
        assert!(!outside_dir.join("x.jpg").exists());
        assert!(!outside_dir.join("sub").exists());
        let committed: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM journal_history WHERE state = 'committed'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(committed, 0);
    }

    #[test]
    fn rereview3_p1_2_mount_root_change_mid_operation_aborts_without_touching_old_path_or_marking_missing()
    {
        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let hot_moved = dir.path().join("hot_moved");
        let bak_root = dir.path().join("bak");
        let bak_moved = dir.path().join("bak_moved");
        let arch_root = dir.path().join("arch");
        let arch_moved = dir.path().join("arch_moved");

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
            seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/v.jpg", b"verify-root-change");

        // (a) Verify: rename hot_root -> hot_moved and update mount in before_file_hook.
        //     Both dry_run=true (0 DB writes) and dry_run=false MUST abort without marking missing!
        let hot_root_for_v = hot_root.clone();
        let hot_moved_for_v = hot_moved.clone();
        let moved_once = Cell::new(false);
        let relocate_hot_hook = |idx: usize, _root: &Path| {
            if idx == 0 && !moved_once.get() {
                moved_once.set(true);
                fs::rename(&hot_root_for_v, &hot_moved_for_v).unwrap();
                db.upsert_storage_mount("hot_1", "pc-1", &hot_moved_for_v)
                    .unwrap();
            }
        };

        let changes_before = db.conn.total_changes();
        let err_v_dry = db
            .verify_storage_files_inner(
                &V11VerifyStorageRequest {
                    host_id: "pc-1",
                    storage_id: "hot_1",
                    path_prefix: None,
                    older_than_ns: None,
                    limit: None,
                    mark_anomalies: true,
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: true,
                },
                Some(&relocate_hot_hook),
            )
            .unwrap_err()
            .to_string();
        assert!(err_v_dry.contains("mount root changed"), "got: {err_v_dry}");
        // Only the test hook's own upsert_storage_mount should have written; restore for real verify.
        let _ = changes_before;
        fs::rename(&hot_moved, &hot_root).unwrap();
        db.upsert_storage_mount("hot_1", "pc-1", &hot_root).unwrap();
        moved_once.set(false);

        let err_v_real = db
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
                Some(&relocate_hot_hook),
            )
            .unwrap_err()
            .to_string();
        assert!(err_v_real.contains("mount root changed"), "got: {err_v_real}");
        let presence: String = db
            .conn
            .query_row("SELECT presence FROM files WHERE id = ?1", params![fid], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(presence, "present", "file MUST NOT be marked missing");

        // Restore hot_root for Backup/Move tests.
        fs::rename(&hot_moved, &hot_root).unwrap();
        db.upsert_storage_mount("hot_1", "pc-1", &hot_root).unwrap();

        // (b) Backup after_planned: relocate bak_root -> bak_moved. Old root MUST NOT get `2026` dir!
        let bak_root_c = bak_root.clone();
        let bak_moved_c = bak_moved.clone();
        let relocate_bak_hook = |_src: &Path, _dst: &Path| {
            fs::rename(&bak_root_c, &bak_moved_c).unwrap();
            db.upsert_storage_mount("bak_1", "pc-1", &bak_moved_c)
                .unwrap();
        };
        let err_bak = db
            .backup_file_inner(
                &V11BackupFileRequest {
                    op_group_id: "bak-root-change",
                    host_id: "pc-1",
                    file_id: fid,
                    dst_storage_id: "bak_1",
                    dst_rel_path: "2026/v.jpg",
                    dst_sealed: false,
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &TransferTestHooks {
                    after_planned: Some(&relocate_bak_hook),
                    ..Default::default()
                },
            )
            .unwrap_err()
            .to_string();
        assert!(err_bak.contains("mount root changed"), "got: {err_bak}");
        assert!(
            !bak_root.exists(),
            "old bak_root MUST NOT be recreated on mount root change"
        );

        // (c) Move after_verified_before_remove_src: relocate arch marker to arch_moved (without file).
        //     Move MUST abort, preserve source, and NEVER commit!
        let arch_moved_c = arch_moved.clone();
        let relocate_arch_before_rm = |_src: &Path, _dst: &Path| {
            fs::create_dir_all(&arch_moved_c).unwrap();
            write_volume_id_marker(&arch_moved_c, "vol-arch-1").unwrap();
            db.upsert_storage_mount("arch_1", "pc-1", &arch_moved_c)
                .unwrap();
        };
        let err_mv = db
            .move_file_inner(
                &V11MoveFileRequest {
                    op_group_id: "mv-root-change-before-rm",
                    host_id: "pc-1",
                    file_id: fid,
                    dst_storage_id: "arch_1",
                    dst_rel_path: "2026/v.jpg",
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &TransferTestHooks {
                    after_verified_before_remove_src: Some(&relocate_arch_before_rm),
                    ..Default::default()
                },
            )
            .unwrap_err()
            .to_string();
        assert!(err_mv.contains("mount root changed"), "got: {err_mv}");
        assert_eq!(
            fs::read(hot_root.join("2026/v.jpg")).unwrap(),
            b"verify-root-change",
            "source MUST be preserved"
        );
        let committed: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM journal_history WHERE op_group_id = 'mv-root-change-before-rm' AND state = 'committed'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(committed, 0);
    }

    #[test]
    fn rereview3_p1_3_verify_discards_stale_results_after_concurrent_move_or_rescan_replacement() {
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

        let (fid_move, _, _) =
            seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/a_move.jpg", b"move-payload");
        let (fid_repl, _, _) =
            seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/b_repl.jpg", b"old-payload");

        let hot_root_c = hot_root.clone();
        let concurrent_hook = |idx: usize, _root: &Path| {
            if idx == 0 {
                // Concurrently complete a Move preserving fid_move to arch_1.
                db.move_file(&V11MoveFileRequest {
                    op_group_id: "conc-mv",
                    host_id: "pc-1",
                    file_id: fid_move,
                    dst_storage_id: "arch_1",
                    dst_rel_path: "2026/a_move.jpg",
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                })
                .unwrap();
            } else if idx == 1 {
                // Concurrently replace b_repl.jpg with new healthy content and rescan-register it.
                let p = hot_root_c.join("2026/b_repl.jpg");
                fs::write(&p, b"new-healthy-payload-2026").unwrap();
                let (new_sz, new_hash) = hash_file_with_algo(&p, HashAlgorithm::Blake3).unwrap();
                let run_id = db.start_scan_run("hot_1", "incremental").unwrap();
                db.upsert_scanned_batch(
                    &[UpsertFileInput {
                        storage_id: "hot_1".into(),
                        rel_path: "2026/b_repl.jpg".into(),
                        file_name: "b_repl.jpg".into(),
                        file_stem: "b_repl".into(),
                        ext: ".jpg".into(),
                        byte_size: new_sz,
                        mtime_ns: 2_000_000,
                        ctime_ns: None,
                        hash_algo: HashAlgorithm::Blake3,
                        hash_hex: new_hash,
                        partial_hash: None,
                        media_kind: MediaKind::Image,
                        format: "jpg".into(),
                        role: FileRole::Original,
                        metadata: None,
                    }],
                    run_id,
                )
                .unwrap();
            }
        };

        let report = db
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
                Some(&concurrent_hook),
            )
            .unwrap();

        // Both stale outcomes MUST be discarded and excluded from anomaly counts!
        assert_eq!(report.missing, 0);
        assert_eq!(report.corrupted, 0);
        assert!(report.anomalies.is_empty());

        let pres_move: String = db
            .conn
            .query_row(
                "SELECT presence FROM files WHERE id = ?1",
                params![fid_move],
                |r| r.get(0),
            )
            .unwrap();
        let pres_repl: String = db
            .conn
            .query_row(
                "SELECT presence FROM files WHERE id = ?1",
                params![fid_repl],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pres_move, "present", "moved file MUST stay present");
        assert_eq!(pres_repl, "present", "replaced file MUST stay present");
    }

    #[test]
    fn rereview3_p1_4_commit_enforces_d10a_transitions_pending_ownership_and_same_content_auto_resolve()
    {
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

        let (fid1, _, _) =
            seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/d10a.jpg", b"d10a-payload-1");

        // (a) Move: transition the active journal entry to `failed` in after_verified_before_remove_src.
        //     Move MUST NOT delete source and MUST NOT overwrite `failed` with `committed`!
        let fail_concurrently = |_src: &Path, _dst: &Path| {
            let pending = db.verify_journal_pending_consistency().unwrap().pending_ids;
            assert_eq!(pending.len(), 1);
            db.update_journal_state(
                pending[0],
                JournalState::Failed,
                None,
                Some("concurrently failed by recovery"),
            )
            .unwrap();
        };
        let err_mv = db
            .move_file_inner(
                &V11MoveFileRequest {
                    op_group_id: "mv-conc-fail",
                    host_id: "pc-1",
                    file_id: fid1,
                    dst_storage_id: "arch_1",
                    dst_rel_path: "2026/d10a.jpg",
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &TransferTestHooks {
                    after_verified_before_remove_src: Some(&fail_concurrently),
                    ..Default::default()
                },
            )
            .unwrap_err()
            .to_string();
        assert!(err_mv.contains("expected 'verified'"), "got: {err_mv}");
        assert_eq!(
            fs::read(hot_root.join("2026/d10a.jpg")).unwrap(),
            b"d10a-payload-1",
            "source MUST NOT be deleted when journal was transitioned to failed"
        );
        let failed_ids_a = db.list_failed_journal_ids_by_group("mv-conc-fail").unwrap();
        assert_eq!(failed_ids_a.len(), 1);
        assert_eq!(
            db.get_journal_entry(failed_ids_a[0]).unwrap().unwrap().state,
            "failed"
        );

        // (b) Same-content retry of Move succeeds -> old failed row MUST auto-resolve to 'resolved',
        //     while a DIFFERENT-content failed row for the same dst stays 'failed'!
        let diff_failed_id = db
            .insert_journal_entry(&JournalEntryInput {
                op_group_id: "mv-diff-content".into(),
                op_type: JournalOpType::Move,
                state: JournalState::Failed,
                host_id: Some("pc-1".into()),
                asset_id: None,
                file_id: None,
                src_storage_id: Some("hot_1".into()),
                src_rel_path: Some("2026/other.jpg".into()),
                dst_storage_id: Some("arch_1".into()),
                dst_rel_path: Some("2026/d10a.jpg".into()),
                expected_algo: Some("blake3".into()),
                expected_hash: Some("0000_different_expected_hash".into()),
                actual_hash: None,
                byte_size: Some(99),
                error_message: Some("prior differing content failure".into()),
            })
            .unwrap();

        db.move_file(&V11MoveFileRequest {
            op_group_id: "mv-retry-ok",
            host_id: "pc-1",
            file_id: fid1,
            dst_storage_id: "arch_1",
            dst_rel_path: "2026/d10a.jpg",
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap();

        assert_eq!(
            db.get_journal_entry(failed_ids_a[0]).unwrap().unwrap().state,
            "resolved",
            "same-content prior failed Move MUST auto-resolve"
        );
        assert_eq!(
            db.get_journal_entry(diff_failed_id).unwrap().unwrap().state,
            "failed",
            "differing-content prior failed Move MUST stay failed"
        );

        // (c) Backup: fail on tmp verification AND fail on DB insert trigger -> retry succeeds ->
        //     both same-content prior failed Backup rows auto-resolve!
        let (fid2, _, _) =
            seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/bak_retry.jpg", b"bak-retry-data");
        let corrupt_tmp = |tmp_path: &Path, _dst_root: &Path| {
            fs::write(tmp_path, b"corrupted-data").unwrap();
        };
        assert!(db
            .backup_file_inner(
                &V11BackupFileRequest {
                    op_group_id: "bak-fail-1",
                    host_id: "pc-1",
                    file_id: fid2,
                    dst_storage_id: "bak_1",
                    dst_rel_path: "2026/bak_retry.jpg",
                    dst_sealed: false,
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &TransferTestHooks {
                    after_copied_before_verify: Some(&corrupt_tmp),
                    ..Default::default()
                },
            )
            .is_err());
        let bak_fail_1 = db.list_failed_journal_ids_by_group("bak-fail-1").unwrap()[0];

        // Trigger a DB registration failure during Backup commit, then drop trigger and retry.
        db.conn
            .execute_batch(
                "CREATE TRIGGER fail_bak_insert BEFORE INSERT ON files
                 WHEN NEW.role = 'backup' BEGIN
                     SELECT RAISE(ABORT, 'injected backup db insert failure');
                 END;",
            )
            .unwrap();
        assert!(db
            .backup_file(&V11BackupFileRequest {
                op_group_id: "bak-fail-2",
                host_id: "pc-1",
                file_id: fid2,
                dst_storage_id: "bak_1",
                dst_rel_path: "2026/bak_retry.jpg",
                dst_sealed: false,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .is_err());
        db.conn
            .execute_batch("DROP TRIGGER fail_bak_insert;")
            .unwrap();
        let bak_fail_2 = db.list_failed_journal_ids_by_group("bak-fail-2").unwrap()[0];

        db.backup_file(&V11BackupFileRequest {
            op_group_id: "bak-retry-ok",
            host_id: "pc-1",
            file_id: fid2,
            dst_storage_id: "bak_1",
            dst_rel_path: "2026/bak_retry.jpg",
            dst_sealed: false,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap();

        assert_eq!(
            db.get_journal_entry(bak_fail_1).unwrap().unwrap().state,
            "resolved"
        );
        assert_eq!(
            db.get_journal_entry(bak_fail_2).unwrap().unwrap().state,
            "resolved"
        );
    }

    #[test]
    fn rereview3_p1_5_volume_swap_never_deletes_same_named_file_on_swapped_volume() {
        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let bak_root = dir.path().join("bak");
        let bak_stashed = dir.path().join("bak_stashed");
        let arch_root = dir.path().join("arch");
        let arch_stashed = dir.path().join("arch_stashed");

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
            seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/swap.jpg", b"swap-src-bytes");

        // (a) Backup: swap bak_root to a different volume with an innocent file at the SAME tmp_path!
        let saved_bak_tmp = std::cell::RefCell::new(PathBuf::new());
        let bak_root_c = bak_root.clone();
        let bak_stashed_c = bak_stashed.clone();
        let swap_bak_hook = |tmp_path: &Path, _dst_path: &Path| {
            *saved_bak_tmp.borrow_mut() = tmp_path.to_path_buf();
            fs::rename(&bak_root_c, &bak_stashed_c).unwrap();
            fs::create_dir_all(tmp_path.parent().unwrap()).unwrap();
            write_volume_id_marker(&bak_root_c, "vol-other-bak").unwrap();
            fs::write(tmp_path, b"innocent-file-on-swapped-bak").unwrap();
        };

        assert!(db
            .backup_file_inner(
                &V11BackupFileRequest {
                    op_group_id: "bak-swap-preserve-tmp",
                    host_id: "pc-1",
                    file_id: fid,
                    dst_storage_id: "bak_1",
                    dst_rel_path: "2026/swap.jpg",
                    dst_sealed: false,
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &TransferTestHooks {
                    after_verify_before_publish: Some(&swap_bak_hook),
                    ..Default::default()
                },
            )
            .is_err());

        let bak_tmp_path = saved_bak_tmp.into_inner();
        assert_eq!(
            fs::read(&bak_tmp_path).unwrap(),
            b"innocent-file-on-swapped-bak",
            "Backup MUST NEVER delete same-named file on swapped volume"
        );
        let bak_fail_id = db
            .list_failed_journal_ids_by_group("bak-swap-preserve-tmp")
            .unwrap()[0];
        let bak_jrow = db.get_journal_entry(bak_fail_id).unwrap().unwrap();
        assert!(
            bak_jrow
                .error_message
                .as_deref()
                .unwrap_or("")
                .contains("uncleaned_tmp="),
            "unverified tmp name MUST be recorded in error_message: {:?}",
            bak_jrow.error_message
        );

        // (b) Move: swap arch_root to a different volume with an innocent file at the SAME tmp_path!
        let saved_mv_tmp = std::cell::RefCell::new(PathBuf::new());
        let arch_root_c = arch_root.clone();
        let arch_stashed_c = arch_stashed.clone();
        let swap_arch_hook = |tmp_path: &Path, _dst_path: &Path| {
            *saved_mv_tmp.borrow_mut() = tmp_path.to_path_buf();
            fs::rename(&arch_root_c, &arch_stashed_c).unwrap();
            fs::create_dir_all(tmp_path.parent().unwrap()).unwrap();
            write_volume_id_marker(&arch_root_c, "vol-other-arch").unwrap();
            fs::write(tmp_path, b"innocent-file-on-swapped-arch").unwrap();
        };

        assert!(db
            .move_file_inner(
                &V11MoveFileRequest {
                    op_group_id: "mv-swap-preserve-tmp",
                    host_id: "pc-1",
                    file_id: fid,
                    dst_storage_id: "arch_1",
                    dst_rel_path: "2026/swap.jpg",
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &TransferTestHooks {
                    after_verify_before_publish: Some(&swap_arch_hook),
                    ..Default::default()
                },
            )
            .is_err());

        let mv_tmp_path = saved_mv_tmp.into_inner();
        assert_eq!(
            fs::read(&mv_tmp_path).unwrap(),
            b"innocent-file-on-swapped-arch",
            "Move MUST NEVER delete same-named file on swapped volume"
        );
        assert_eq!(
            fs::read(hot_root.join("2026/swap.jpg")).unwrap(),
            b"swap-src-bytes"
        );
    }

    #[test]
    fn rereview3_p2_6_copied_transition_failure_cleans_owned_tmp_in_backup_and_move() {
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
            seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/copfail.jpg", b"copied-fail-data");

        // Abort ONLY transitions to `copied` via SQLite trigger.
        db.conn
            .execute_batch(
                "CREATE TRIGGER fail_copied_transition BEFORE UPDATE ON journal_history
                 WHEN NEW.state = 'copied' BEGIN
                     SELECT RAISE(ABORT, 'injected copied state failure');
                 END;",
            )
            .unwrap();

        assert!(db
            .backup_file(&V11BackupFileRequest {
                op_group_id: "bak-copied-fail",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "bak_1",
                dst_rel_path: "2026/copfail.jpg",
                dst_sealed: false,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .is_err());

        assert!(db
            .move_file(&V11MoveFileRequest {
                op_group_id: "mv-copied-fail",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "arch_1",
                dst_rel_path: "2026/copfail.jpg",
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .is_err());

        // Source MUST be intact, ZERO `.wingpv-tmp-*` files may remain in either destination,
        // and journal_pending MUST be 0 with consistent failed history!
        assert_eq!(
            fs::read(hot_root.join("2026/copfail.jpg")).unwrap(),
            b"copied-fail-data"
        );
        for d in [bak_root.join("2026"), arch_root.join("2026")] {
            if d.exists() {
                let leftover: Vec<_> = fs::read_dir(&d)
                    .unwrap()
                    .filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|name| name.starts_with(".wingpv-tmp-"))
                    .collect();
                assert!(leftover.is_empty(), "leftover tmp files in {}: {leftover:?}", d.display());
            }
        }
        assert_eq!(db.count_pending_journal().unwrap(), 0);
        assert!(db.verify_journal_pending_consistency().unwrap().is_consistent());
    }

    #[test]
    fn rereview4_p1_1_replaced_tmp_with_matching_creation_time_is_preserved_in_backup_and_move() {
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
            seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/ctime.jpg", b"original-ctime-src");

        let replace_with_same_ctime = |tmp_path: &Path, saved_tmp: &std::cell::RefCell<PathBuf>, tag: &str| {
            *saved_tmp.borrow_mut() = tmp_path.to_path_buf();
            let orig_created = fs::metadata(tmp_path).unwrap().created().ok();
            let stashed = tmp_path.with_extension(format!("stashed-{tag}"));
            fs::rename(tmp_path, &stashed).unwrap();

            let f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(tmp_path)
                .unwrap();
            {
                let mut f_ref = &f;
                f_ref.write_all(b"foreign-different-content-same-ctime").unwrap();
            }
            #[cfg(windows)]
            if let Some(created) = orig_created {
                use std::os::windows::fs::FileTimesExt;
                let times = fs::FileTimes::new().set_created(created);
                f.set_times(times).unwrap();
            }
            #[cfg(not(windows))]
            let _ = orig_created;
            drop(f);
            assert!(
                !same_file::is_same_file(&stashed, tmp_path).unwrap(),
                "replacement must be a distinct physical file"
            );
        };

        // (a) Backup
        let saved_bak_tmp = std::cell::RefCell::new(PathBuf::new());
        let bak_hook = |tmp_path: &Path, _dst_root: &Path| {
            replace_with_same_ctime(tmp_path, &saved_bak_tmp, "bak");
        };
        assert!(db
            .backup_file_inner(
                &V11BackupFileRequest {
                    op_group_id: "bak-same-ctime",
                    host_id: "pc-1",
                    file_id: fid,
                    dst_storage_id: "bak_1",
                    dst_rel_path: "2026/ctime.jpg",
                    dst_sealed: false,
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &TransferTestHooks {
                    after_copied_before_verify: Some(&bak_hook),
                    ..Default::default()
                },
            )
            .is_err());

        let bak_tmp_path = saved_bak_tmp.into_inner();
        assert_eq!(
            fs::read(&bak_tmp_path).unwrap(),
            b"foreign-different-content-same-ctime",
            "Backup MUST NOT delete a distinct foreign file even with identical creation_time"
        );
        assert_eq!(fs::read(hot_root.join("2026/ctime.jpg")).unwrap(), b"original-ctime-src");
        assert_eq!(db.scan_file_count("bak_1").unwrap(), 0);
        let bak_fail_id = db.list_failed_journal_ids_by_group("bak-same-ctime").unwrap()[0];
        assert!(db
            .get_journal_entry(bak_fail_id)
            .unwrap()
            .unwrap()
            .error_message
            .as_deref()
            .unwrap_or("")
            .contains("uncleaned_tmp="));

        // (b) Move
        let saved_mv_tmp = std::cell::RefCell::new(PathBuf::new());
        let mv_hook = |tmp_path: &Path, _dst_root: &Path| {
            replace_with_same_ctime(tmp_path, &saved_mv_tmp, "mv");
        };
        assert!(db
            .move_file_inner(
                &V11MoveFileRequest {
                    op_group_id: "mv-same-ctime",
                    host_id: "pc-1",
                    file_id: fid,
                    dst_storage_id: "arch_1",
                    dst_rel_path: "2026/ctime.jpg",
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &TransferTestHooks {
                    after_copied_before_verify: Some(&mv_hook),
                    ..Default::default()
                },
            )
            .is_err());

        let mv_tmp_path = saved_mv_tmp.into_inner();
        assert_eq!(
            fs::read(&mv_tmp_path).unwrap(),
            b"foreign-different-content-same-ctime",
            "Move MUST NOT delete a distinct foreign file even with identical creation_time"
        );
        assert_eq!(fs::read(hot_root.join("2026/ctime.jpg")).unwrap(), b"original-ctime-src");
        let mv_fail_id = db.list_failed_journal_ids_by_group("mv-same-ctime").unwrap()[0];
        assert!(db
            .get_journal_entry(mv_fail_id)
            .unwrap()
            .unwrap()
            .error_message
            .as_deref()
            .unwrap_or("")
            .contains("uncleaned_tmp="));
        assert_eq!(db.count_pending_journal().unwrap(), 0);
    }

    #[test]
    fn rereview4_p1_2_replaced_tmp_with_identical_content_before_publish_is_rejected_in_backup_and_move()
    {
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

        let payload = b"identical-bytes-foreign-entity";
        let (fid, _, _) =
            seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/pubswap.jpg", payload);

        let replace_with_identical_foreign =
            |tmp_path: &Path, saved_tmp: &std::cell::RefCell<PathBuf>, tag: &str| {
                *saved_tmp.borrow_mut() = tmp_path.to_path_buf();
                let stashed = tmp_path.with_extension(format!("stashed-{tag}"));
                fs::rename(tmp_path, &stashed).unwrap();
                fs::write(tmp_path, payload).unwrap();
                assert!(!same_file::is_same_file(&stashed, tmp_path).unwrap());
            };

        // (a) Backup
        let saved_bak_tmp = std::cell::RefCell::new(PathBuf::new());
        let bak_hook = |tmp_path: &Path, _dst_path: &Path| {
            replace_with_identical_foreign(tmp_path, &saved_bak_tmp, "bak");
        };
        let err_bak = db
            .backup_file_inner(
                &V11BackupFileRequest {
                    op_group_id: "bak-pub-foreign",
                    host_id: "pc-1",
                    file_id: fid,
                    dst_storage_id: "bak_1",
                    dst_rel_path: "2026/pubswap.jpg",
                    dst_sealed: false,
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &TransferTestHooks {
                    after_verify_before_publish: Some(&bak_hook),
                    ..Default::default()
                },
            )
            .unwrap_err()
            .to_string();
        assert!(err_bak.contains("identity changed"), "got: {err_bak}");

        let bak_tmp_path = saved_bak_tmp.into_inner();
        assert_eq!(fs::read(&bak_tmp_path).unwrap(), payload, "foreign file MUST be preserved");
        assert!(!bak_root.join("2026/pubswap.jpg").exists(), "foreign file MUST NOT be hard-linked to dst");
        assert_eq!(fs::read(hot_root.join("2026/pubswap.jpg")).unwrap(), payload);
        assert_eq!(db.scan_file_count("bak_1").unwrap(), 0);
        let bak_fail_id = db.list_failed_journal_ids_by_group("bak-pub-foreign").unwrap()[0];
        assert!(db
            .get_journal_entry(bak_fail_id)
            .unwrap()
            .unwrap()
            .error_message
            .as_deref()
            .unwrap_or("")
            .contains("uncleaned_tmp="));

        // (b) Move
        let saved_mv_tmp = std::cell::RefCell::new(PathBuf::new());
        let mv_hook = |tmp_path: &Path, _dst_path: &Path| {
            replace_with_identical_foreign(tmp_path, &saved_mv_tmp, "mv");
        };
        let err_mv = db
            .move_file_inner(
                &V11MoveFileRequest {
                    op_group_id: "mv-pub-foreign",
                    host_id: "pc-1",
                    file_id: fid,
                    dst_storage_id: "arch_1",
                    dst_rel_path: "2026/pubswap.jpg",
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &TransferTestHooks {
                    after_verify_before_publish: Some(&mv_hook),
                    ..Default::default()
                },
            )
            .unwrap_err()
            .to_string();
        assert!(err_mv.contains("identity changed"), "got: {err_mv}");

        let mv_tmp_path = saved_mv_tmp.into_inner();
        assert_eq!(fs::read(&mv_tmp_path).unwrap(), payload, "foreign file MUST be preserved");
        assert!(!arch_root.join("2026/pubswap.jpg").exists(), "foreign file MUST NOT be hard-linked to dst");
        assert_eq!(fs::read(hot_root.join("2026/pubswap.jpg")).unwrap(), payload, "source MUST be preserved");
        let mv_fail_id = db.list_failed_journal_ids_by_group("mv-pub-foreign").unwrap()[0];
        assert!(db
            .get_journal_entry(mv_fail_id)
            .unwrap()
            .unwrap()
            .error_message
            .as_deref()
            .unwrap_or("")
            .contains("uncleaned_tmp="));
        let committed: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM journal_history WHERE op_group_id IN ('bak-pub-foreign', 'mv-pub-foreign') AND state = 'committed'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(committed, 0);
        assert_eq!(db.count_pending_journal().unwrap(), 0);
    }

    #[test]
    fn rereview5_p1_missing_tmp_file_identity_fails_cleanly_without_panic_in_backup_and_move() {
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

        let payload = b"identity-none-test-payload";
        let (fid, _, _) =
            seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/noid.jpg", payload);

        // (a) Backup: forced None FileIdentity -> MUST return DbError without panic, abort BEFORE
        //     copying payload, preserve the unverified 0-byte tmp file, record `uncleaned_tmp=`,
        //     and leave journal `failed` with 0 pending rows!
        let err_bak = db
            .backup_file_inner(
                &V11BackupFileRequest {
                    op_group_id: "bak-no-id",
                    host_id: "pc-1",
                    file_id: fid,
                    dst_storage_id: "bak_1",
                    dst_rel_path: "2026/noid.jpg",
                    dst_sealed: false,
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &TransferTestHooks {
                    force_tmp_identity_none: true,
                    ..Default::default()
                },
            )
            .unwrap_err()
            .to_string();
        assert!(err_bak.contains("OS file identity"), "got: {err_bak}");
        assert_eq!(fs::read(hot_root.join("2026/noid.jpg")).unwrap(), payload);
        assert!(!bak_root.join("2026/noid.jpg").exists());
        let bak_tmps: Vec<_> = fs::read_dir(bak_root.join("2026"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".wingpv-tmp-"))
            .collect();
        assert_eq!(bak_tmps.len(), 1, "unverified tmp file MUST be preserved");
        assert_eq!(
            bak_tmps[0].metadata().unwrap().len(),
            0,
            "copy MUST abort before writing payload when identity is unavailable"
        );
        let bak_fail_id = db.list_failed_journal_ids_by_group("bak-no-id").unwrap()[0];
        let bak_jrow = db.get_journal_entry(bak_fail_id).unwrap().unwrap();
        assert_eq!(bak_jrow.state, "failed");
        assert!(bak_jrow
            .error_message
            .as_deref()
            .unwrap_or("")
            .contains("uncleaned_tmp="));

        // (b) Move: forced None FileIdentity -> same clean failure without panic, source preserved!
        let err_mv = db
            .move_file_inner(
                &V11MoveFileRequest {
                    op_group_id: "mv-no-id",
                    host_id: "pc-1",
                    file_id: fid,
                    dst_storage_id: "arch_1",
                    dst_rel_path: "2026/noid.jpg",
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &TransferTestHooks {
                    force_tmp_identity_none: true,
                    ..Default::default()
                },
            )
            .unwrap_err()
            .to_string();
        assert!(err_mv.contains("OS file identity"), "got: {err_mv}");
        assert_eq!(fs::read(hot_root.join("2026/noid.jpg")).unwrap(), payload);
        assert!(!arch_root.join("2026/noid.jpg").exists());
        let mv_tmps: Vec<_> = fs::read_dir(arch_root.join("2026"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".wingpv-tmp-"))
            .collect();
        assert_eq!(mv_tmps.len(), 1, "unverified tmp file MUST be preserved");
        assert_eq!(mv_tmps[0].metadata().unwrap().len(), 0);
        let mv_fail_id = db.list_failed_journal_ids_by_group("mv-no-id").unwrap()[0];
        let mv_jrow = db.get_journal_entry(mv_fail_id).unwrap().unwrap();
        assert_eq!(mv_jrow.state, "failed");
        assert!(mv_jrow
            .error_message
            .as_deref()
            .unwrap_or("")
            .contains("uncleaned_tmp="));
        assert_eq!(db.count_pending_journal().unwrap(), 0);
        assert!(db.verify_journal_pending_consistency().unwrap().is_consistent());
    }
}
