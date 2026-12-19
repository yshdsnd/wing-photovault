//! D9: Schema v11 separated retention entities (`retained`) and immutable retention history
//! (`retention_history`), with live-verified observation, safe quarantine-to-trash transition,
//! last-copy-protected deletion, and conflict-safe explicit-choice restoration.
//!
//! Design contract: `docs/development/schema-v11.md` §退避履歴・D9, `docs/development/benchmarks/b7-retention.md`,
//! Issue #71, and Issue #59.
//!
//! Non-negotiable safety invariants:
//! - `retention_history` is an immutable snapshot of the original file metadata (only `outcome`,
//!   `restored`, `deleted` transition on closure). Never mutates unrelated live `files` rows.
//! - Each active retention (`outcome IS NULL`) has EXACTLY 1 `retained` row initialized with
//!   `observation = 'unknown'`. Closing an event deletes ONLY its `retained` row while preserving
//!   `retention_history`.
//! - External `legacy_id` sequences are maintained per kind in `catalog_meta`
//!   (`retention_seq.trash` / `retention_seq.quarantine`) atomically with history insertion.
//! - Restoration NEVER determines target or asset membership from `source_file` / `source_asset`
//!   alone; it verifies the live held entity, current `asset_contents` membership, `content_id`,
//!   and `restore_role`.
//! - Offline / unobserved / wrong-volume is NEVER `missing` or `corrupted`. Unverifiable entities
//!   abort restore/delete with explicit distinct reasons.
//! - Conflicts NEVER auto-overwrite; explicit choice (`Cancel` or `RestoreToAlternate` with full
//!   re-validation) is required.

use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::Serialize;
use uuid::Uuid;
use wing_photovault_core::model::HashAlgorithm;

use crate::error::{DbError, DbResult};
use crate::model::{JournalEntryInput, JournalOpType, JournalState};
use crate::v11::assets::bump_v11_catalog_generation;
use crate::v11::journal::{ensure_journal_verified_pending_in_tx, transition_journal_state_in_tx};
use crate::v11::metadata::recompute_asset_metadata_in_tx;
use crate::v11::storage::{
    ensure_path_contained_in_root, validate_safe_rel_path, IdentityMatchState,
    IdentityRequirement, V11StoragePolicy,
};
use crate::v11::time::now_utc_ns;
use crate::v11::transfer::{
    check_free_space, hash_file_with_algo, is_same_physical_file, make_tmp_rel_path,
    parse_hash_algo, publish_tmp_exclusively, record_commit_error_preserving_verified_pending,
    resolve_storage_key, split_rel_path_parts, stream_copy_to_tmp, ExpectedMount, OwnedTmpFile,
    PublishOutcome,
};
use crate::v11::V11Database;

// ---------------------------------------------------------------------------
// Public Types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RetentionKind {
    Trash,
    Quarantine,
}

impl RetentionKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Trash => "trash",
            Self::Quarantine => "quarantine",
        }
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw {
            "trash" => Some(Self::Trash),
            "quarantine" => Some(Self::Quarantine),
            _ => None,
        }
    }

    pub const fn seq_meta_key(self) -> &'static str {
        match self {
            Self::Trash => "retention_seq.trash",
            Self::Quarantine => "retention_seq.quarantine",
        }
    }

    pub const fn placeholder_file_role(self) -> &'static str {
        match self {
            Self::Trash => "trashed",
            Self::Quarantine => "quarantined",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RetentionOutcome {
    Restored,
    Deleted,
    Trashed,
    Quarantined,
}

impl RetentionOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Restored => "restored",
            Self::Deleted => "deleted",
            Self::Trashed => "trashed",
            Self::Quarantined => "quarantined",
        }
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw {
            "restored" => Some(Self::Restored),
            "deleted" => Some(Self::Deleted),
            "trashed" => Some(Self::Trashed),
            "quarantined" => Some(Self::Quarantined),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RetentionObservation {
    Unknown,
    Present,
    Missing,
    Corrupted,
}

impl RetentionObservation {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Present => "present",
            Self::Missing => "missing",
            Self::Corrupted => "corrupted",
        }
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw {
            "unknown" => Some(Self::Unknown),
            "present" => Some(Self::Present),
            "missing" => Some(Self::Missing),
            "corrupted" => Some(Self::Corrupted),
            _ => None,
        }
    }
}

/// Snapshot row from `retention_history`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RetentionHistoryRow {
    pub event_id: i64,
    pub kind: RetentionKind,
    pub legacy_id: i64,
    pub source_file: Option<i64>,
    pub source_asset: Option<i64>,
    pub source_content: Option<i64>,
    pub storage: String,
    pub original_path: String,
    pub original_role: String,
    pub held_path: String,
    pub hash_algo: HashAlgorithm,
    pub hash_hex: String,
    pub bytes: u64,
    pub reason: String,
    pub last_copy: Option<bool>,
    pub entered: i64,
    pub expires: Option<i64>,
    pub restored: Option<i64>,
    pub deleted: Option<i64>,
    pub outcome: Option<RetentionOutcome>,
}

/// Active retention entity combining `retained` and its immutable `retention_history` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ActiveRetentionRow {
    pub event_id: i64,
    pub kind: RetentionKind,
    pub legacy_id: i64,
    pub storage_key: i64,
    pub storage_id: String,
    pub held_path: String,
    pub asset_id: Option<i64>,
    pub content_id: i64,
    pub restore_role: String,
    pub observation: RetentionObservation,
    pub original_storage: String,
    pub original_path: String,
    pub source_file: Option<i64>,
    pub hash_algo: HashAlgorithm,
    pub hash_hex: String,
    pub bytes: u64,
}

/// Distinct physical entity status produced by live verification of a retained file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RetentionEntityStatus {
    Unobserved,
    Offline { detail: String },
    WrongVolume { detail: String },
    MissingOnVerifiedStorage,
    ContentMismatch {
        expected_size: u64,
        actual_size: u64,
        expected_hash: String,
        actual_hash: String,
    },
    UnsafePath { detail: String },
    VerifiedPresent { byte_size: u64, hash_hex: String },
}

/// Report returned by `observe_retained_entity`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RetentionObservationReport {
    pub event_id: i64,
    pub kind: RetentionKind,
    pub legacy_id: i64,
    pub storage_id: String,
    pub held_path: String,
    pub status: RetentionEntityStatus,
    pub recorded_observation: RetentionObservation,
}

/// Detailed reason why a restore destination cannot be written without explicit user choice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RestoreConflictReason {
    DiskSameContentDistinctFile,
    DiskDifferingContent {
        actual_size: u64,
        actual_hash: String,
    },
    SamePhysicalFileAsHeld,
    CaseInsensitivePathCollision {
        existing_path: String,
    },
    CatalogRowOnly {
        existing_file_id: i64,
        existing_content_id: Option<i64>,
        existing_presence: String,
    },
    CatalogOccupiedByOther {
        existing_file_id: i64,
        existing_content_id: Option<i64>,
    },
    /// Path is already reserved by an active `retained` entry (including unobserved/missing).
    RetainedPathReserved {
        event_id: i64,
        held_path: String,
    },
}

/// Explicit conflict resolution choice supplied by the caller.
/// Auto-overwriting an existing destination is intentionally NOT offered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreConflictChoice {
    RequireExplicitChoice,
    Cancel,
    RestoreToAlternate {
        dst_storage_id: String,
        dst_rel_path: String,
    },
}

/// Request to move a live cataloged file into Trash or Quarantine (`retention_history` + `retained`).
#[derive(Debug, Clone)]
pub struct PutToRetentionRequest<'a> {
    pub op_group_id: &'a str,
    pub host_id: &'a str,
    pub file_id: i64,
    pub kind: RetentionKind,
    /// Relative path inside the SAME managed storage root where the retained file will be held.
    pub held_rel_path: &'a str,
    pub reason: &'a str,
    /// Expiry timestamp (UTC ns) for `Trash`; must be `None` for `Quarantine`.
    pub expires_ns: Option<i64>,
    pub min_free_bytes: u64,
    pub available_bytes_override: Option<u64>,
    pub identity_req: IdentityRequirement,
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PutToRetentionOutcome {
    pub dry_run: bool,
    pub event_id: Option<i64>,
    pub legacy_id: Option<i64>,
    pub journal_id: Option<i64>,
    pub last_copy: Option<bool>,
}

/// Request to transition an active Quarantine entry into Trash (closes Quarantine, opens Trash).
#[derive(Debug, Clone)]
pub struct QuarantineToTrashRequest<'a> {
    pub op_group_id: &'a str,
    pub host_id: &'a str,
    pub quarantine_event_id: i64,
    pub new_trash_held_rel_path: &'a str,
    pub reason: &'a str,
    pub expires_ns: Option<i64>,
    pub min_free_bytes: u64,
    pub available_bytes_override: Option<u64>,
    pub identity_req: IdentityRequirement,
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QuarantineToTrashOutcome {
    pub dry_run: bool,
    pub closed_quarantine_event_id: i64,
    pub new_trash_event_id: Option<i64>,
    pub new_trash_legacy_id: Option<i64>,
    pub journal_id: Option<i64>,
    pub entity_unusable: Option<RetentionEntityStatus>,
}

/// Request to permanently delete an active retained file after verifying its live entity & content.
#[derive(Debug, Clone)]
pub struct DeleteRetainedRequest<'a> {
    pub op_group_id: &'a str,
    pub host_id: &'a str,
    pub event_id: i64,
    /// If `false`, refuses deletion when no other present healthy copy of `content_id` exists.
    pub allow_last_copy: bool,
    pub identity_req: IdentityRequirement,
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum DeleteRetainedOutcome {
    Deleted {
        dry_run: bool,
        event_id: i64,
        journal_id: Option<i64>,
    },
    EntityUnusable {
        event_id: i64,
        status: RetentionEntityStatus,
    },
}

/// Request to restore an active retained file safely after live entity verification.
#[derive(Debug, Clone)]
pub struct RestoreRetainedRequest<'a> {
    pub op_group_id: &'a str,
    pub host_id: &'a str,
    pub event_id: i64,
    pub conflict_choice: RestoreConflictChoice,
    pub min_free_bytes: u64,
    pub available_bytes_override: Option<u64>,
    pub identity_req: IdentityRequirement,
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum RestoreRetainedOutcome {
    Restored {
        dry_run: bool,
        event_id: i64,
        restored_file_id: Option<i64>,
        asset_id: Option<i64>,
        dst_storage_id: String,
        dst_rel_path: String,
        restore_role: String,
        journal_id: Option<i64>,
    },
    Conflict {
        event_id: i64,
        dst_storage_id: String,
        dst_rel_path: String,
        reasons: Vec<RestoreConflictReason>,
    },
    Cancelled {
        event_id: i64,
    },
    EntityUnusable {
        event_id: i64,
        status: RetentionEntityStatus,
    },
}

// ---------------------------------------------------------------------------
// Internal Helpers & Test Hooks
// ---------------------------------------------------------------------------

type DualPathHook<'a> = &'a dyn Fn(&Path, &Path);

#[derive(Default)]
struct RetentionTestHooks<'a> {
    after_planned: Option<DualPathHook<'a>>,
    after_copied_before_verify: Option<DualPathHook<'a>>,
    after_verify_before_publish: Option<DualPathHook<'a>>,
    after_publish_before_verified: Option<DualPathHook<'a>>,
    after_verified_before_remove_src: Option<DualPathHook<'a>>,
    after_remove_src_before_db_commit: Option<DualPathHook<'a>>,
    force_tmp_identity_none: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CatalogDestPlan {
    Unregistered,
    Placeholder { file_id: i64 },
}

impl V11Database {
    /// Exercise the real allocator on a private verification copy. Never commit probe IDs.
    pub fn probe_retention_ids(conn: &mut rusqlite::Connection) -> DbResult<(i64, i64)> {
        let tx = conn.transaction()?;
        let trash = next_retention_legacy_id_in_tx(&tx, RetentionKind::Trash)?;
        let quarantine = next_retention_legacy_id_in_tx(&tx, RetentionKind::Quarantine)?;
        tx.rollback()?;
        Ok((trash, quarantine))
    }
}

fn next_retention_legacy_id_in_tx(tx: &Transaction<'_>, kind: RetentionKind) -> DbResult<i64> {
    let meta_key = kind.seq_meta_key();
    let meta_raw: Option<String> = tx
        .query_row(
            "SELECT value FROM catalog_meta WHERE key = ?1",
            params![meta_key],
            |r| r.get(0),
        )
        .optional()?;
    let meta_seq = match meta_raw {
        Some(raw) => raw.trim().parse::<i64>().map_err(|_| {
            DbError::UnsupportedSchema(format!(
                "corrupt catalog_meta '{meta_key}' value '{raw}': expected non-negative integer"
            ))
        })?,
        None => 0,
    };
    if meta_seq < 0 {
        return Err(DbError::UnsupportedSchema(format!(
            "corrupt catalog_meta '{meta_key}' value {meta_seq}: must be >= 0"
        )));
    }
    let max_existing: i64 = tx.query_row(
        "SELECT COALESCE(MAX(legacy_id), 0) FROM retention_history WHERE kind = ?1",
        params![kind.as_str()],
        |r| r.get(0),
    )?;
    let next_id = meta_seq
        .max(max_existing)
        .checked_add(1)
        .ok_or_else(|| DbError::UnsupportedSchema(format!("{meta_key} sequence overflow")))?;
    tx.execute(
        "INSERT INTO catalog_meta (key, value, updated_at)
         VALUES (?1, ?2, datetime('now'))
         ON CONFLICT(key) DO UPDATE SET
            value = excluded.value,
            updated_at = excluded.updated_at",
        params![meta_key, next_id.to_string()],
    )?;
    Ok(next_id)
}

fn resolve_current_asset_for_content(
    conn: &rusqlite::Connection,
    content_id: i64,
) -> DbResult<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT asset_id FROM asset_contents WHERE content_id = ?1",
            params![content_id],
            |r| r.get(0),
        )
        .optional()?)
}

fn encode_d9_recovery_meta(payload: &serde_json::Value) -> String {
    format!("d9_recovery={payload}")
}

fn record_d9_commit_error_preserving_verified_pending(
    conn: &rusqlite::Connection,
    journal_id: i64,
    actual_hash: Option<&str>,
    error_message: &str,
) {
    let existing: Option<String> = conn
        .query_row(
            "SELECT error_message FROM journal_history WHERE id = ?1",
            params![journal_id],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    let combined = match existing.filter(|s| !s.is_empty()) {
        Some(prev) => format!("{prev} | commit_error: {error_message}"),
        None => format!("commit_error: {error_message}"),
    };
    record_commit_error_preserving_verified_pending(conn, journal_id, actual_hash, &combined);
}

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
fn ensure_no_pending_journal_for_path(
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
fn ensure_held_path_not_shadowed_by_live_file(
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
fn ensure_retention_dest_unreserved(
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
fn find_retained_reservation(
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
fn find_case_insensitive_file_collision(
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
struct VerifiedHealthyCopy {
    file_id: i64,
    storage_key: i64,
    rel_path: String,
    expected_mount: ExpectedMount,
    full_path: PathBuf,
}

fn count_other_present_copies(
    conn: &rusqlite::Connection,
    content_id: i64,
    exclude_file_id: Option<i64>,
) -> DbResult<i64> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM files
         WHERE content_id = ?1
           AND presence = 'present'
           AND role NOT IN ('deleted', 'trashed', 'quarantined')
           AND (?2 IS NULL OR id != ?2)",
        params![content_id, exclude_file_id],
        |r| r.get(0),
    )?)
}

fn verify_content_matches_history_in_tx(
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

/// Insert `retention_history` (with atomic `legacy_id` allocation) and its matching single
/// `retained` row (`observation = 'unknown'`) inside an existing write transaction.
#[allow(clippy::too_many_arguments)]
pub(crate) fn insert_retention_and_entity_in_tx(
    tx: &Transaction<'_>,
    kind: RetentionKind,
    source_file: Option<i64>,
    source_asset: Option<i64>,
    content_id: i64,
    storage_key: i64,
    storage_id: &str,
    original_path: &str,
    original_role: &str,
    held_path: &str,
    hash_algo: HashAlgorithm,
    hash_hex: &str,
    bytes: u64,
    reason: &str,
    last_copy: Option<bool>,
    entered: i64,
    expires: Option<i64>,
    restore_role: &str,
) -> DbResult<(i64, i64)> {
    validate_safe_rel_path(original_path)?;
    // Explicit external CLI quarantine destinations, like migrated v10 entries,
    // retain their absolute location. Mount-relative APIs reject these on use.
    if !std::path::Path::new(held_path).is_absolute() {
        validate_safe_rel_path(held_path)?;
    }
    verify_content_matches_history_in_tx(tx, content_id, hash_algo, hash_hex, bytes)?;

    // Reject duplicate active retained path on the same storage before inserting history.
    let dup_exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM retained WHERE storage_key = ?1 AND held_path = ?2)",
        params![storage_key, held_path],
        |r| r.get(0),
    )?;
    if dup_exists {
        return Err(DbError::InvalidInput(format!(
            "refusing retention: active retained entity already exists at '{storage_id}:{held_path}'"
        )));
    }

    let legacy_id = next_retention_legacy_id_in_tx(tx, kind)?;
    let last_copy_int = last_copy.map(|b| if b { 1i64 } else { 0i64 });
    tx.execute(
        "INSERT INTO retention_history (
            kind, legacy_id, source_file, source_asset, source_content,
            storage, original_path, original_role, held_path,
            hash_algo, hash_hex, bytes, reason, last_copy,
            entered, expires, restored, deleted, outcome
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5,
            ?6, ?7, ?8, ?9,
            ?10, ?11, ?12, ?13, ?14,
            ?15, ?16, NULL, NULL, NULL
         )",
        params![
            kind.as_str(),
            legacy_id,
            source_file,
            source_asset,
            content_id,
            storage_id,
            original_path,
            original_role,
            held_path,
            hash_algo.as_str(),
            hash_hex,
            bytes as i64,
            reason,
            last_copy_int,
            entered,
            expires,
        ],
    )?;
    let event_id = tx.last_insert_rowid();

    // Always bind `retained.asset_id` to CURRENT `asset_contents` ownership (not historical source_asset).
    let current_asset_id = resolve_current_asset_for_content(tx, content_id)?;
    tx.execute(
        "INSERT INTO retained (
            event_id, storage_key, held_path, asset_id, content_id, restore_role, observation
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'unknown')",
        params![
            event_id,
            storage_key,
            held_path,
            current_asset_id,
            content_id,
            restore_role,
        ],
    )?;

    Ok((event_id, legacy_id))
}

/// Close an active retention event inside an existing write transaction:
/// updates ONLY `outcome` (+ `restored` or `deleted` timestamp) on `retention_history` while
/// keeping all snapshot columns immutable, and removes EXACTLY 1 matching row from `retained`.
pub(crate) fn close_retention_event_in_tx(
    tx: &Transaction<'_>,
    event_id: i64,
    outcome: RetentionOutcome,
    now_ns: i64,
) -> DbResult<()> {
    let (restored_ts, deleted_ts) = match outcome {
        RetentionOutcome::Restored => (Some(now_ns), None),
        RetentionOutcome::Deleted => (None, Some(now_ns)),
        RetentionOutcome::Trashed | RetentionOutcome::Quarantined => (None, None),
    };
    let hist_updated = tx.execute(
        "UPDATE retention_history
         SET outcome = ?1,
             restored = COALESCE(?2, restored),
             deleted = COALESCE(?3, deleted)
         WHERE event_id = ?4 AND outcome IS NULL",
        params![outcome.as_str(), restored_ts, deleted_ts, event_id],
    )?;
    if hist_updated != 1 {
        return Err(DbError::InvalidInput(format!(
            "refusing to close retention event #{event_id}: event is missing or already closed"
        )));
    }
    let retained_deleted = tx.execute(
        "DELETE FROM retained WHERE event_id = ?1",
        params![event_id],
    )?;
    if retained_deleted != 1 {
        return Err(DbError::UnsupportedSchema(format!(
            "inconsistent retention state: closing active event #{event_id} deleted {retained_deleted} retained row(s) (expected 1)"
        )));
    }
    Ok(())
}

fn row_to_history(r: &rusqlite::Row<'_>) -> rusqlite::Result<RetentionHistoryRow> {
    let kind_raw: String = r.get(1)?;
    let algo_raw: String = r.get(10)?;
    let last_copy_raw: Option<i64> = r.get(14)?;
    let outcome_raw: Option<String> = r.get(19)?;
    Ok(RetentionHistoryRow {
        event_id: r.get(0)?,
        kind: RetentionKind::parse_str(&kind_raw).unwrap_or(RetentionKind::Trash),
        legacy_id: r.get(2)?,
        source_file: r.get(3)?,
        source_asset: r.get(4)?,
        source_content: r.get(5)?,
        storage: r.get(6)?,
        original_path: r.get(7)?,
        original_role: r.get(8)?,
        held_path: r.get(9)?,
        hash_algo: parse_hash_algo(&algo_raw),
        hash_hex: r.get(11)?,
        bytes: r.get::<_, i64>(12)?.max(0) as u64,
        reason: r.get(13)?,
        last_copy: last_copy_raw.map(|v| v != 0),
        entered: r.get(15)?,
        expires: r.get(16)?,
        restored: r.get(17)?,
        deleted: r.get(18)?,
        outcome: outcome_raw.as_deref().and_then(RetentionOutcome::parse_str),
    })
}

fn row_to_active(r: &rusqlite::Row<'_>) -> rusqlite::Result<ActiveRetentionRow> {
    let kind_raw: String = r.get(1)?;
    let obs_raw: String = r.get(9)?;
    let algo_raw: String = r.get(13)?;
    Ok(ActiveRetentionRow {
        event_id: r.get(0)?,
        kind: RetentionKind::parse_str(&kind_raw).unwrap_or(RetentionKind::Trash),
        legacy_id: r.get(2)?,
        storage_key: r.get(3)?,
        storage_id: r.get(4)?,
        held_path: r.get(5)?,
        asset_id: r.get(6)?,
        content_id: r.get(7)?,
        restore_role: r.get(8)?,
        observation: RetentionObservation::parse_str(&obs_raw)
            .unwrap_or(RetentionObservation::Unknown),
        original_storage: r.get(10)?,
        original_path: r.get(11)?,
        source_file: r.get(12)?,
        hash_algo: parse_hash_algo(&algo_raw),
        hash_hex: r.get(14)?,
        bytes: r.get::<_, i64>(15)?.max(0) as u64,
    })
}

// ---------------------------------------------------------------------------
// V11Database: Retention History, Active Entities, Observation, & Safe Restore
// ---------------------------------------------------------------------------

impl V11Database {
    /// Fetch a `retention_history` row by `event_id`.
    pub fn get_retention_history(&self, event_id: i64) -> DbResult<Option<RetentionHistoryRow>> {
        self.conn
            .query_row(
                "SELECT event_id, kind, legacy_id, source_file, source_asset, source_content,
                        storage, original_path, original_role, held_path, hash_algo, hash_hex,
                        bytes, reason, last_copy, entered, expires, restored, deleted, outcome
                 FROM retention_history
                 WHERE event_id = ?1",
                params![event_id],
                row_to_history,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Fetch a `retention_history` row by `(kind, legacy_id)`.
    pub fn get_retention_history_by_legacy_id(
        &self,
        kind: RetentionKind,
        legacy_id: i64,
    ) -> DbResult<Option<RetentionHistoryRow>> {
        self.conn
            .query_row(
                "SELECT event_id, kind, legacy_id, source_file, source_asset, source_content,
                        storage, original_path, original_role, held_path, hash_algo, hash_hex,
                        bytes, reason, last_copy, entered, expires, restored, deleted, outcome
                 FROM retention_history
                 WHERE kind = ?1 AND legacy_id = ?2",
                params![kind.as_str(), legacy_id],
                row_to_history,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Fetch an active `retained` entity joined with its `retention_history` row.
    pub fn get_active_retention(&self, event_id: i64) -> DbResult<Option<ActiveRetentionRow>> {
        self.conn
            .query_row(
                "SELECT r.event_id, h.kind, h.legacy_id, r.storage_key, s.id, r.held_path,
                        r.asset_id, r.content_id, r.restore_role, r.observation,
                        h.storage, h.original_path, h.source_file, h.hash_algo, h.hash_hex, h.bytes
                 FROM retained r
                 JOIN retention_history h ON h.event_id = r.event_id
                 JOIN storage_config s ON s.storage_key = r.storage_key
                 WHERE r.event_id = ?1 AND h.outcome IS NULL",
                params![event_id],
                row_to_active,
            )
            .optional()
            .map_err(Into::into)
    }

    /// List active `retained` entities, optionally filtered by `kind`.
    pub fn list_active_retentions(
        &self,
        kind: Option<RetentionKind>,
    ) -> DbResult<Vec<ActiveRetentionRow>> {
        let mut sql = String::from(
            "SELECT r.event_id, h.kind, h.legacy_id, r.storage_key, s.id, r.held_path,
                    r.asset_id, r.content_id, r.restore_role, r.observation,
                    h.storage, h.original_path, h.source_file, h.hash_algo, h.hash_hex, h.bytes
             FROM retained r
             JOIN retention_history h ON h.event_id = r.event_id
             JOIN storage_config s ON s.storage_key = r.storage_key
             WHERE h.outcome IS NULL",
        );
        let mut binds: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(k) = kind {
            sql.push_str(" AND h.kind = ?");
            binds.push(k.as_str().to_string().into());
        }
        sql.push_str(" ORDER BY h.entered DESC, r.event_id DESC");
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(binds), row_to_active)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// DB-only preflight inspection of an active retention entity (`restore_plan` equivalent).
    ///
    /// Performs ZERO filesystem I/O and ZERO DB mutations. Distinguishes `Unobserved`
    /// (`observation == 'unknown'`) from `MissingOnVerifiedStorage` / `ContentMismatch` so callers
    /// never mistake an unobserved entity for a verified or missing one.
    pub fn check_retained_observation_cached(
        &self,
        event_id: i64,
    ) -> DbResult<RetentionEntityStatus> {
        let active = self.get_active_retention(event_id)?.ok_or_else(|| {
            DbError::InvalidInput(format!(
                "no active retained entity found for event_id #{event_id}"
            ))
        })?;
        verify_content_matches_history_in_tx(
            &self.conn,
            active.content_id,
            active.hash_algo,
            &active.hash_hex,
            active.bytes,
        )?;
        Ok(match active.observation {
            RetentionObservation::Unknown => RetentionEntityStatus::Unobserved,
            RetentionObservation::Missing => RetentionEntityStatus::MissingOnVerifiedStorage,
            RetentionObservation::Corrupted => RetentionEntityStatus::ContentMismatch {
                expected_size: active.bytes,
                actual_size: 0,
                expected_hash: active.hash_hex,
                actual_hash: String::new(),
            },
            RetentionObservation::Present => RetentionEntityStatus::VerifiedPresent {
                byte_size: active.bytes,
                hash_hex: active.hash_hex,
            },
        })
    }

    /// Live-probe and classify the physical entity of an active `retained` row.
    ///
    /// - Strictly distinguishes `Unobserved`, `Offline`, `WrongVolume`, `MissingOnVerifiedStorage`,
    ///   `ContentMismatch`, `UnsafePath`, and `VerifiedPresent`.
    /// - NEVER writes `missing` or `corrupted` when offline, unmounted, or on a wrong volume.
    /// - When `dry_run == true` or `persist_observation == false`, performs ZERO DB writes.
    pub fn observe_retained_entity(
        &self,
        event_id: i64,
        host_id: &str,
        identity_req: IdentityRequirement,
        persist_observation: bool,
        dry_run: bool,
    ) -> DbResult<RetentionObservationReport> {
        let active = self.get_active_retention(event_id)?.ok_or_else(|| {
            DbError::InvalidInput(format!(
                "no active retained entity found for event_id #{event_id}"
            ))
        })?;
        verify_content_matches_history_in_tx(
            &self.conn,
            active.content_id,
            active.hash_algo,
            &active.hash_hex,
            active.bytes,
        )?;

        // When persist_observation == false, also run the live mount probe in dry-run mode
        // so `mount_probe` is NEVER written (true ZERO DB writes).
        let probe_dry_run = dry_run || !persist_observation;
        let (status, new_obs) = self.probe_retained_entity_live(
            &active,
            host_id,
            V11StoragePolicy::ReadSource,
            identity_req,
            probe_dry_run,
        )?;

        let mut recorded_observation = active.observation;
        if !dry_run && persist_observation {
            if let Some(obs) = new_obs {
                self.conn.execute(
                    "UPDATE retained SET observation = ?1 WHERE event_id = ?2",
                    params![obs.as_str(), event_id],
                )?;
                recorded_observation = obs;
            }
        }

        Ok(RetentionObservationReport {
            event_id: active.event_id,
            kind: active.kind,
            legacy_id: active.legacy_id,
            storage_id: active.storage_id,
            held_path: active.held_path,
            status,
            recorded_observation,
        })
    }

    /// Internal live entity verification returning `(status, persistable_observation)`.
    /// Only returns `Some(obs)` when the verified expected storage is online and identity-matched.
    fn probe_retained_entity_live(
        &self,
        active: &ActiveRetentionRow,
        host_id: &str,
        policy: V11StoragePolicy,
        identity_req: IdentityRequirement,
        dry_run: bool,
    ) -> DbResult<(RetentionEntityStatus, Option<RetentionObservation>)> {
        // First validate DB-sourced held_path syntactically before touching disk.
        if let Err(e) = validate_safe_rel_path(&active.held_path) {
            return Ok((
                RetentionEntityStatus::UnsafePath {
                    detail: e.to_string(),
                },
                None,
            ));
        }

        let assess = match self.probe_mount_live(&active.storage_id, host_id, dry_run) {
            Ok(a) => a,
            Err(e) => {
                return Ok((
                    RetentionEntityStatus::Offline {
                        detail: e.to_string(),
                    },
                    None,
                ));
            }
        };

        match &assess.match_state {
            IdentityMatchState::Unobserved => {
                return Ok((RetentionEntityStatus::Unobserved, None));
            }
            IdentityMatchState::Unmounted
            | IdentityMatchState::Offline
            | IdentityMatchState::Failed => {
                return Ok((
                    RetentionEntityStatus::Offline {
                        detail: format!(
                            "storage '{}' is offline or unmounted on host '{host_id}' ({:?})",
                            active.storage_id, assess.match_state
                        ),
                    },
                    None,
                ));
            }
            IdentityMatchState::Mismatch {
                expected_id,
                detected_id,
            } => {
                return Ok((
                    RetentionEntityStatus::WrongVolume {
                        detail: format!(
                            "storage '{}' volume mismatch: expected '{expected_id}', detected '{detected_id}'",
                            active.storage_id
                        ),
                    },
                    None,
                ));
            }
            IdentityMatchState::MissingMarker { expected_id } => {
                return Ok((
                    RetentionEntityStatus::WrongVolume {
                        detail: format!(
                            "storage '{}' missing volume marker (expected '{expected_id}')",
                            active.storage_id
                        ),
                    },
                    None,
                ));
            }
            IdentityMatchState::Unregistered { .. }
                if identity_req == IdentityRequirement::RequireVerified =>
            {
                return Ok((
                    RetentionEntityStatus::WrongVolume {
                        detail: format!(
                            "storage '{}' has unregistered volume_id while RequireVerified is enforced",
                            active.storage_id
                        ),
                    },
                    None,
                ));
            }
            IdentityMatchState::Verified { .. } | IdentityMatchState::Unregistered { .. } => {}
        }

        // Enforce operation policy (e.g., ManagedWrite rejects read_only/external/retired).
        self.verify_live_for_operation(
            &active.storage_id,
            host_id,
            policy,
            identity_req,
            false,
            dry_run,
        )?;

        let Some(root) = assess.root_path else {
            return Ok((
                RetentionEntityStatus::Offline {
                    detail: format!(
                        "storage '{}' has no mount root on host '{host_id}'",
                        active.storage_id
                    ),
                },
                None,
            ));
        };
        let expected_mount = ExpectedMount {
            storage_id: active.storage_id.clone(),
            root_path: root.clone(),
            expected_volume_id: assess.storage.volume_id.clone(),
        };

        let held_full = match ensure_path_contained_in_root(&root, &active.held_path, false) {
            Ok(p) => p,
            Err(e) => {
                return Ok((
                    RetentionEntityStatus::UnsafePath {
                        detail: e.to_string(),
                    },
                    None,
                ));
            }
        };

        let exists = match held_full.try_exists() {
            Ok(v) => v,
            Err(io_err) => {
                // Re-check mount health so disconnect is classified as Offline, not missing.
                if self
                    .reverify_expected_mount_live(
                        &expected_mount,
                        host_id,
                        V11StoragePolicy::ReadSource,
                        identity_req,
                        false,
                        dry_run,
                    )
                    .is_err()
                {
                    return Ok((
                        RetentionEntityStatus::Offline {
                            detail: format!("storage disconnected during check: {io_err}"),
                        },
                        None,
                    ));
                }
                return Err(io_err.into());
            }
        };

        if !exists {
            if self
                .reverify_expected_mount_live(
                    &expected_mount,
                    host_id,
                    V11StoragePolicy::ReadSource,
                    identity_req,
                    false,
                    dry_run,
                )
                .is_err()
            {
                return Ok((
                    RetentionEntityStatus::Offline {
                        detail: "storage mount or volume changed during existence check".into(),
                    },
                    None,
                ));
            }
            return Ok((
                RetentionEntityStatus::MissingOnVerifiedStorage,
                Some(RetentionObservation::Missing),
            ));
        }

        let (actual_size, actual_hash) = match hash_file_with_algo(&held_full, active.hash_algo) {
            Ok(v) => v,
            Err(e) => {
                if self
                    .reverify_expected_mount_live(
                        &expected_mount,
                        host_id,
                        V11StoragePolicy::ReadSource,
                        identity_req,
                        false,
                        dry_run,
                    )
                    .is_err()
                {
                    return Ok((
                        RetentionEntityStatus::Offline {
                            detail: format!("storage disconnected during hash read: {e}"),
                        },
                        None,
                    ));
                }
                return Err(e);
            }
        };

        if actual_size != active.bytes || actual_hash != active.hash_hex {
            if self
                .reverify_expected_mount_live(
                    &expected_mount,
                    host_id,
                    V11StoragePolicy::ReadSource,
                    identity_req,
                    false,
                    dry_run,
                )
                .is_err()
            {
                return Ok((
                    RetentionEntityStatus::WrongVolume {
                        detail: "storage mount or volume changed during content hash verification"
                            .into(),
                    },
                    None,
                ));
            }
            return Ok((
                RetentionEntityStatus::ContentMismatch {
                    expected_size: active.bytes,
                    actual_size,
                    expected_hash: active.hash_hex.clone(),
                    actual_hash,
                },
                Some(RetentionObservation::Corrupted),
            ));
        }

        Ok((
            RetentionEntityStatus::VerifiedPresent {
                byte_size: actual_size,
                hash_hex: actual_hash,
            },
            Some(RetentionObservation::Present),
        ))
    }

    /// Locate and live-verify at least one independent healthy copy of `content_id` on the
    /// current `host_id` (verified mount/volume, contained path, distinct physical file from
    /// `exclude_held_path`, exact size + hash match, and no active pending journal referencing it).
    ///
    /// Offline, unmounted, mismatched, unreadable, or aliased candidates are skipped (Fail Closed
    /// toward preserving the retained copy).
    #[allow(clippy::too_many_arguments)]
    fn verify_independent_live_healthy_copy(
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
                V11StoragePolicy::ReadSource,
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
                    V11StoragePolicy::ReadSource,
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
    fn reverify_healthy_copy_live(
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
            V11StoragePolicy::ReadSource,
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

    // -----------------------------------------------------------------------
    // 1. Put File Into Retention (Trash / Quarantine)
    // -----------------------------------------------------------------------

    /// Safely move a cataloged file into Trash or Quarantine on its own managed storage,
    /// recording an immutable `retention_history` snapshot and a single `retained` row with
    /// initial `observation = 'unknown'`.
    pub fn put_to_retention(
        &self,
        req: &PutToRetentionRequest<'_>,
    ) -> DbResult<PutToRetentionOutcome> {
        self.put_to_retention_inner(req, &RetentionTestHooks::default())
    }

    fn put_to_retention_inner(
        &self,
        req: &PutToRetentionRequest<'_>,
        hooks: &RetentionTestHooks<'_>,
    ) -> DbResult<PutToRetentionOutcome> {
        validate_safe_rel_path(req.held_rel_path)?;
        if req.kind == RetentionKind::Quarantine && req.expires_ns.is_some() {
            return Err(DbError::InvalidInput(
                "quarantine retention must not set expires_ns".into(),
            ));
        }

        struct PutSourceRow {
            storage_key: i64,
            storage_id: String,
            rel_path: String,
            role: String,
            presence: String,
            byte_size_raw: i64,
            content_id_opt: Option<i64>,
            asset_id: Option<i64>,
            algo_opt: Option<String>,
            hash_opt: Option<String>,
        }
        let src_row: Option<PutSourceRow> = self
            .conn
            .query_row(
                "SELECT f.storage_key, s.id, f.rel_path, f.role, f.presence,
                        f.byte_size, f.content_id, f.asset_id, c.hash_algo, c.hash_hex
                 FROM files f
                 JOIN storage_config s ON s.storage_key = f.storage_key
                 LEFT JOIN contents c ON c.id = f.content_id
                 WHERE f.id = ?1",
                params![req.file_id],
                |r| {
                    Ok(PutSourceRow {
                        storage_key: r.get(0)?,
                        storage_id: r.get(1)?,
                        rel_path: r.get(2)?,
                        role: r.get(3)?,
                        presence: r.get(4)?,
                        byte_size_raw: r.get(5)?,
                        content_id_opt: r.get(6)?,
                        asset_id: r.get(7)?,
                        algo_opt: r.get(8)?,
                        hash_opt: r.get(9)?,
                    })
                },
            )
            .optional()?;
        let Some(PutSourceRow {
            storage_key: src_sk,
            storage_id: src_storage_id,
            rel_path: src_rel_path,
            role: src_role,
            presence: src_presence,
            byte_size_raw: src_byte_size_raw,
            content_id_opt: src_content_id_opt,
            asset_id: src_asset_id,
            algo_opt: src_algo_opt,
            hash_opt: src_hash_opt,
        }) = src_row
        else {
            return Err(DbError::InvalidInput(format!(
                "unknown file_id #{}",
                req.file_id
            )));
        };
        validate_safe_rel_path(&src_rel_path)?;
        if src_presence != "present" {
            return Err(DbError::InvalidInput(format!(
                "refusing retention of file #{}: presence is '{src_presence}', expected 'present'",
                req.file_id
            )));
        }
        if matches!(src_role.as_str(), "deleted" | "trashed" | "quarantined") {
            return Err(DbError::InvalidInput(format!(
                "refusing retention of file #{}: ineligible role '{src_role}'",
                req.file_id
            )));
        }
        let Some(content_id) = src_content_id_opt else {
            return Err(DbError::InvalidInput(format!(
                "refusing retention of file #{}: missing content_id",
                req.file_id
            )));
        };
        let (Some(algo_str), Some(hash_hex)) = (src_algo_opt, src_hash_opt) else {
            return Err(DbError::InvalidInput(format!(
                "refusing retention of file #{}: missing recorded content hash",
                req.file_id
            )));
        };
        let hash_algo = parse_hash_algo(&algo_str);
        let byte_size = src_byte_size_raw.max(0) as u64;

        if rel_paths_case_eq(&src_rel_path, req.held_rel_path) {
            return Err(DbError::InvalidInput(format!(
                "refusing retention: held_rel_path '{}' collides with source rel_path '{src_rel_path}'",
                req.held_rel_path
            )));
        }

        // Refuse if source path itself is already reserved by an active retained entry (double-registered catalog).
        ensure_path_not_reserved_by_retained(&self.conn, src_sk, &src_storage_id, &src_rel_path)?;

        // Refuse if active pending journal references this file.
        let pending_refs: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM journal_pending WHERE file_id = ?1",
            params![req.file_id],
            |r| r.get(0),
        )?;
        if pending_refs > 0 {
            return Err(DbError::InvalidInput(format!(
                "refusing retention of file #{}: {pending_refs} pending journal operation(s) reference it",
                req.file_id
            )));
        }

        ensure_no_pending_journal_for_path(&self.conn, &src_storage_id, &src_rel_path, None)?;
        ensure_no_pending_journal_for_path(&self.conn, &src_storage_id, req.held_rel_path, None)?;

        // Refuse duplicate path in EITHER `retained` OR `files` (case-insensitively).
        ensure_retention_dest_unreserved(&self.conn, src_sk, &src_storage_id, req.held_rel_path)?;

        // Live authorization (ManagedWrite protects read_only, external, backup, retired, offline, mismatch).
        let assess = self.verify_live_for_operation(
            &src_storage_id,
            req.host_id,
            V11StoragePolicy::ManagedWrite,
            req.identity_req,
            false,
            req.dry_run,
        )?;
        let root = assess.root_path.ok_or_else(|| {
            DbError::InvalidInput(format!(
                "verified storage '{src_storage_id}' has no mount root on host '{}'",
                req.host_id
            ))
        })?;
        let expected_mount = ExpectedMount {
            storage_id: src_storage_id.clone(),
            root_path: root.clone(),
            expected_volume_id: assess.storage.volume_id.clone(),
        };

        let src_path = ensure_path_contained_in_root(&root, &src_rel_path, true)?;
        let held_path = ensure_path_contained_in_root(&root, req.held_rel_path, false)?;
        ensure_physical_path_not_aliased_to_retained(
            &self.conn,
            src_sk,
            &src_storage_id,
            &root,
            &src_path,
        )?;
        ensure_physical_path_not_aliased_to_retained(
            &self.conn,
            src_sk,
            &src_storage_id,
            &root,
            &held_path,
        )?;
        if is_same_physical_file(&src_path, &held_path)? {
            return Err(DbError::InvalidInput(format!(
                "refusing retention: held path '{}' refers to the same physical file as source",
                held_path.display()
            )));
        }
        if held_path.try_exists()? {
            return Err(DbError::InvalidInput(format!(
                "refusing retention: held destination '{}' already exists on disk",
                held_path.display()
            )));
        }

        let (actual_sz, actual_hash) = hash_file_with_algo(&src_path, hash_algo)?;
        if actual_sz != byte_size || actual_hash != hash_hex {
            return Err(DbError::InvalidInput(format!(
                "refusing retention of file #{}: source content on disk ({actual_sz}:{actual_hash}) differs from catalog ({byte_size}:{hash_hex})",
                req.file_id
            )));
        }

        check_free_space(
            &root,
            &src_storage_id,
            byte_size,
            req.min_free_bytes,
            req.available_bytes_override,
        )?;

        let other_copies = count_other_present_copies(&self.conn, content_id, Some(req.file_id))?;
        let last_copy = match req.kind {
            RetentionKind::Trash => Some(other_copies == 0),
            RetentionKind::Quarantine => None,
        };

        if req.dry_run {
            return Ok(PutToRetentionOutcome {
                dry_run: true,
                event_id: None,
                legacy_id: None,
                journal_id: None,
                last_copy,
            });
        }

        let op_type = match req.kind {
            RetentionKind::Trash => JournalOpType::TrashPut,
            RetentionKind::Quarantine => JournalOpType::Quarantine,
        };
        let recovery_meta = encode_d9_recovery_meta(&serde_json::json!({
            "op": op_type.as_str(),
            "kind": req.kind.as_str(),
            "file_id": req.file_id,
            "reason": req.reason,
            "expires_ns": req.expires_ns,
            "restore_role": src_role,
        }));
        let journal_id = self.insert_journal_entry(&JournalEntryInput {
            op_group_id: req.op_group_id.to_string(),
            op_type,
            state: JournalState::Planned,
            host_id: Some(req.host_id.to_string()),
            asset_id: src_asset_id,
            file_id: Some(req.file_id),
            src_storage_id: Some(src_storage_id.clone()),
            src_rel_path: Some(src_rel_path.clone()),
            dst_storage_id: Some(src_storage_id.clone()),
            dst_rel_path: Some(req.held_rel_path.to_string()),
            expected_algo: Some(hash_algo.as_str().to_string()),
            expected_hash: Some(hash_hex.clone()),
            actual_hash: None,
            byte_size: Some(byte_size as i64),
            error_message: Some(recovery_meta),
        })?;

        if let Some(hook) = hooks.after_planned {
            hook(&root, &held_path);
        }

        let mut observed_actual_hash: Option<String> = None;
        let mut active_tmp: Option<OwnedTmpFile> = None;
        let copy_and_verify_res = (|| -> DbResult<()> {
            self.reverify_expected_mount_live(
                &expected_mount,
                req.host_id,
                V11StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&root, &src_rel_path, true)?;
            ensure_path_contained_in_root(&root, req.held_rel_path, false)?;
            if let Some(parent) = held_path.parent() {
                fs::create_dir_all(parent)?;
            }
            ensure_path_contained_in_root(&root, req.held_rel_path, false)?;

            let tmp_name = format!(".wingpv-tmp-{}-{}", journal_id, Uuid::now_v7());
            let tmp_rel_path = make_tmp_rel_path(req.held_rel_path, &tmp_name);
            let tmp_path = ensure_path_contained_in_root(&root, &tmp_rel_path, false)?;
            let copy_out = stream_copy_to_tmp(&src_path, &tmp_path, hooks.force_tmp_identity_none);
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
                hook(&tmp_path, &root);
            }

            self.reverify_expected_mount_live(
                &expected_mount,
                req.host_id,
                V11StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&root, &tmp_rel_path, true)?;

            let (ver_sz, ver_hash) = hash_file_with_algo(&tmp_path, hash_algo)?;
            observed_actual_hash = Some(ver_hash.clone());
            if ver_sz != byte_size || ver_hash != hash_hex {
                return Err(DbError::InvalidInput(format!(
                    "retention copy verification hash mismatch: expected {byte_size}:{hash_hex}, got {ver_sz}:{ver_hash}"
                )));
            }

            if let Some(hook) = hooks.after_verify_before_publish {
                hook(&tmp_path, &held_path);
            }

            self.reverify_expected_mount_live(
                &expected_mount,
                req.host_id,
                V11StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&root, req.held_rel_path, false)?;
            ensure_path_contained_in_root(&root, &tmp_rel_path, true)?;

            let Some(tmp_for_pub) = active_tmp.clone() else {
                return Err(DbError::InvalidInput(format!(
                    "refusing to publish '{}': missing owned temporary file record",
                    held_path.display()
                )));
            };
            match publish_tmp_exclusively(&tmp_for_pub, &held_path)? {
                PublishOutcome::Published => {
                    active_tmp = None;
                }
                PublishOutcome::AlreadyExists => {
                    active_tmp = None;
                    return Err(DbError::InvalidInput(format!(
                        "refusing retention: held path '{}' appeared concurrently on disk",
                        held_path.display()
                    )));
                }
            }

            if let Some(hook) = hooks.after_publish_before_verified {
                hook(&src_path, &held_path);
            }

            ensure_path_contained_in_root(&root, req.held_rel_path, true)?;
            if is_same_physical_file(&src_path, &held_path)? {
                return Err(DbError::InvalidInput(format!(
                    "refusing retention: published held path '{}' is the same physical file as source",
                    held_path.display()
                )));
            }
            let (pub_sz, pub_hash) = hash_file_with_algo(&held_path, hash_algo)?;
            observed_actual_hash = Some(pub_hash.clone());
            if pub_sz != byte_size || pub_hash != hash_hex {
                return Err(DbError::InvalidInput(format!(
                    "retention published file hash mismatch: expected {byte_size}:{hash_hex}, got {pub_sz}:{pub_hash}"
                )));
            }

            self.reverify_expected_mount_live(
                &expected_mount,
                req.host_id,
                V11StoragePolicy::ManagedWrite,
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
                hook(&src_path, &held_path);
            }

            self.reverify_expected_mount_live(
                &expected_mount,
                req.host_id,
                V11StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&root, req.held_rel_path, true)?;
            ensure_path_contained_in_root(&root, &src_rel_path, true)?;
            if is_same_physical_file(&src_path, &held_path)? {
                return Err(DbError::InvalidInput(
                    "refusing source removal: source and held path refer to same physical file"
                        .into(),
                ));
            }
            let (chk_held_sz, chk_held_hash) = hash_file_with_algo(&held_path, hash_algo)?;
            if chk_held_sz != byte_size || chk_held_hash != hash_hex {
                return Err(DbError::InvalidInput(
                    "refusing source removal: held copy changed before source removal".into(),
                ));
            }
            let (chk_src_sz, chk_src_hash) = hash_file_with_algo(&src_path, hash_algo)?;
            if chk_src_sz != byte_size || chk_src_hash != hash_hex {
                return Err(DbError::InvalidInput(
                    "refusing source removal: source file modified externally before removal"
                        .into(),
                ));
            }
            Ok(())
        })();

        if let Err(err) = copy_and_verify_res {
            let mut err_msg = err.to_string();
            if let Some(ref tmp) = active_tmp {
                if let Some(note) = self.safe_cleanup_owned_tmp(
                    &expected_mount,
                    req.host_id,
                    V11StoragePolicy::ManagedWrite,
                    req.identity_req,
                    false,
                    tmp,
                ) {
                    err_msg = format!("{err_msg}; {note}");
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

        let now = now_utc_ns()?;
        let mut src_removed = false;
        let commit_res = (|| -> DbResult<(i64, i64)> {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            ensure_journal_verified_pending_in_tx(&tx, journal_id, Some(req.file_id))?;
            ensure_path_not_reserved_by_retained(&tx, src_sk, &src_storage_id, &src_rel_path)?;
            ensure_retention_dest_unreserved(&tx, src_sk, &src_storage_id, req.held_rel_path)?;

            let still_live: bool = tx.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM files
                    WHERE id = ?1 AND storage_key = ?2 AND rel_path = ?3
                      AND content_id = ?4 AND presence = 'present' AND role = ?5
                 )",
                params![req.file_id, src_sk, src_rel_path, content_id, src_role],
                |r| r.get(0),
            )?;
            if !still_live {
                return Err(DbError::InvalidInput(format!(
                    "refusing retention commit: source file #{} changed concurrently in catalog",
                    req.file_id
                )));
            }

            fs::remove_file(&src_path)?;
            src_removed = true;

            if let Some(hook) = hooks.after_remove_src_before_db_commit {
                hook(&src_path, &held_path);
            }

            transition_journal_state_in_tx(
                &tx,
                journal_id,
                JournalState::Committed,
                observed_actual_hash.as_deref(),
                None,
                now,
            )?;

            let (event_id, legacy_id) = insert_retention_and_entity_in_tx(
                &tx,
                req.kind,
                Some(req.file_id),
                src_asset_id,
                content_id,
                src_sk,
                &src_storage_id,
                &src_rel_path,
                &src_role,
                req.held_rel_path,
                hash_algo,
                &hash_hex,
                byte_size,
                req.reason,
                last_copy,
                now,
                req.expires_ns,
                &src_role,
            )?;

            let updated_file = tx.execute(
                "UPDATE files
                 SET role = ?1, presence = 'missing', updated_at = ?2
                 WHERE id = ?3 AND storage_key = ?4 AND rel_path = ?5 AND content_id = ?6",
                params![
                    req.kind.placeholder_file_role(),
                    now,
                    req.file_id,
                    src_sk,
                    src_rel_path,
                    content_id
                ],
            )?;
            if updated_file != 1 {
                return Err(DbError::InvalidInput(format!(
                    "retention placeholder update affected {updated_file} row(s) for file #{}",
                    req.file_id
                )));
            }

            if let Some(cur_aid) = resolve_current_asset_for_content(&tx, content_id)? {
                let _ = recompute_asset_metadata_in_tx(&tx, cur_aid, true)?;
            }
            bump_v11_catalog_generation(&tx)?;
            tx.commit()?;
            Ok((event_id, legacy_id))
        })();

        match commit_res {
            Ok((event_id, legacy_id)) => Ok(PutToRetentionOutcome {
                dry_run: false,
                event_id: Some(event_id),
                legacy_id: Some(legacy_id),
                journal_id: Some(journal_id),
                last_copy,
            }),
            Err(err) => {
                if src_removed {
                    record_d9_commit_error_preserving_verified_pending(
                        &self.conn,
                        journal_id,
                        observed_actual_hash.as_deref(),
                        &err.to_string(),
                    );
                } else {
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

    // -----------------------------------------------------------------------
    // 2. Quarantine -> Trash Transition
    // -----------------------------------------------------------------------

    /// Safely move an active Quarantine entity into Trash: closes the Quarantine history row
    /// (`outcome = 'trashed'`, removes old `retained`), allocates a new `retention_seq.trash`
    /// `legacy_id`, and inserts a new active Trash history + `retained` (`observation = 'unknown'`).
    /// Re-running on an already-closed Quarantine event is rejected (no duplicate/reuse).
    pub fn move_quarantine_to_trash(
        &self,
        req: &QuarantineToTrashRequest<'_>,
    ) -> DbResult<QuarantineToTrashOutcome> {
        self.move_quarantine_to_trash_inner(req, &RetentionTestHooks::default())
    }

    fn move_quarantine_to_trash_inner(
        &self,
        req: &QuarantineToTrashRequest<'_>,
        hooks: &RetentionTestHooks<'_>,
    ) -> DbResult<QuarantineToTrashOutcome> {
        validate_safe_rel_path(req.new_trash_held_rel_path)?;

        let active = self
            .get_active_retention(req.quarantine_event_id)?
            .ok_or_else(|| {
                DbError::InvalidInput(format!(
                    "refusing quarantine_to_trash: event #{} is not an active retained entry",
                    req.quarantine_event_id
                ))
            })?;
        if active.kind != RetentionKind::Quarantine {
            return Err(DbError::InvalidInput(format!(
                "refusing quarantine_to_trash: event #{} has kind '{}', expected 'quarantine'",
                req.quarantine_event_id,
                active.kind.as_str()
            )));
        }
        let history = self
            .get_retention_history(req.quarantine_event_id)?
            .ok_or_else(|| {
                DbError::InvalidInput(format!(
                    "missing retention_history for event #{}",
                    req.quarantine_event_id
                ))
            })?;
        verify_content_matches_history_in_tx(
            &self.conn,
            active.content_id,
            active.hash_algo,
            &active.hash_hex,
            active.bytes,
        )?;

        if rel_paths_case_eq(&active.held_path, req.new_trash_held_rel_path) {
            return Err(DbError::InvalidInput(format!(
                "refusing quarantine_to_trash: new trash path '{}' matches current quarantine path",
                req.new_trash_held_rel_path
            )));
        }

        let (entity_status, _) = self.probe_retained_entity_live(
            &active,
            req.host_id,
            V11StoragePolicy::ManagedWrite,
            req.identity_req,
            req.dry_run,
        )?;
        if !matches!(entity_status, RetentionEntityStatus::VerifiedPresent { .. }) {
            return Ok(QuarantineToTrashOutcome {
                dry_run: req.dry_run,
                closed_quarantine_event_id: req.quarantine_event_id,
                new_trash_event_id: None,
                new_trash_legacy_id: None,
                journal_id: None,
                entity_unusable: Some(entity_status),
            });
        }

        let assess = self.verify_live_for_operation(
            &active.storage_id,
            req.host_id,
            V11StoragePolicy::ManagedWrite,
            req.identity_req,
            false,
            req.dry_run,
        )?;
        let root = assess.root_path.ok_or_else(|| {
            DbError::InvalidInput(format!(
                "verified storage '{}' has no mount root on host '{}'",
                active.storage_id, req.host_id
            ))
        })?;
        let expected_mount = ExpectedMount {
            storage_id: active.storage_id.clone(),
            root_path: root.clone(),
            expected_volume_id: assess.storage.volume_id.clone(),
        };

        let old_held_path = ensure_path_contained_in_root(&root, &active.held_path, true)?;
        let new_held_path =
            ensure_path_contained_in_root(&root, req.new_trash_held_rel_path, false)?;
        if is_same_physical_file(&old_held_path, &new_held_path)? {
            return Err(DbError::InvalidInput(
                "refusing quarantine_to_trash: destination refers to same physical file".into(),
            ));
        }
        if new_held_path.try_exists()? {
            return Err(DbError::InvalidInput(format!(
                "refusing quarantine_to_trash: destination '{}' already exists on disk",
                new_held_path.display()
            )));
        }
        ensure_no_pending_journal_for_path(&self.conn, &active.storage_id, &active.held_path, None)?;
        ensure_held_path_not_shadowed_by_live_file(
            &self.conn,
            active.storage_key,
            &active.storage_id,
            &active.held_path,
        )?;
        ensure_no_pending_journal_for_path(
            &self.conn,
            &active.storage_id,
            req.new_trash_held_rel_path,
            None,
        )?;
        ensure_retention_dest_unreserved(
            &self.conn,
            active.storage_key,
            &active.storage_id,
            req.new_trash_held_rel_path,
        )?;

        check_free_space(
            &root,
            &active.storage_id,
            active.bytes,
            req.min_free_bytes,
            req.available_bytes_override,
        )?;

        if req.dry_run {
            return Ok(QuarantineToTrashOutcome {
                dry_run: true,
                closed_quarantine_event_id: req.quarantine_event_id,
                new_trash_event_id: None,
                new_trash_legacy_id: None,
                journal_id: None,
                entity_unusable: None,
            });
        }

        let recovery_meta = encode_d9_recovery_meta(&serde_json::json!({
            "op": "quarantine_to_trash",
            "source_event_id": req.quarantine_event_id,
            "reason": req.reason,
            "expires_ns": req.expires_ns,
            "restore_role": active.restore_role,
        }));
        let journal_id = self.insert_journal_entry(&JournalEntryInput {
            op_group_id: req.op_group_id.to_string(),
            op_type: JournalOpType::QuarantineToTrash,
            state: JournalState::Planned,
            host_id: Some(req.host_id.to_string()),
            asset_id: active.asset_id,
            file_id: None,
            src_storage_id: Some(active.storage_id.clone()),
            src_rel_path: Some(active.held_path.clone()),
            dst_storage_id: Some(active.storage_id.clone()),
            dst_rel_path: Some(req.new_trash_held_rel_path.to_string()),
            expected_algo: Some(active.hash_algo.as_str().to_string()),
            expected_hash: Some(active.hash_hex.clone()),
            actual_hash: None,
            byte_size: Some(active.bytes as i64),
            error_message: Some(recovery_meta),
        })?;

        if let Some(hook) = hooks.after_planned {
            hook(&old_held_path, &new_held_path);
        }

        let mut observed_actual_hash: Option<String> = None;
        let mut active_tmp: Option<OwnedTmpFile> = None;
        let copy_res = (|| -> DbResult<()> {
            self.reverify_expected_mount_live(
                &expected_mount,
                req.host_id,
                V11StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&root, &active.held_path, true)?;
            ensure_path_contained_in_root(&root, req.new_trash_held_rel_path, false)?;
            if let Some(parent) = new_held_path.parent() {
                fs::create_dir_all(parent)?;
            }
            ensure_path_contained_in_root(&root, req.new_trash_held_rel_path, false)?;

            let tmp_name = format!(".wingpv-tmp-{}-{}", journal_id, Uuid::now_v7());
            let tmp_rel_path = make_tmp_rel_path(req.new_trash_held_rel_path, &tmp_name);
            let tmp_path = ensure_path_contained_in_root(&root, &tmp_rel_path, false)?;
            let copy_out =
                stream_copy_to_tmp(&old_held_path, &tmp_path, hooks.force_tmp_identity_none);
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
                hook(&tmp_path, &root);
            }

            self.reverify_expected_mount_live(
                &expected_mount,
                req.host_id,
                V11StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&root, &tmp_rel_path, true)?;
            let (ver_sz, ver_hash) = hash_file_with_algo(&tmp_path, active.hash_algo)?;
            observed_actual_hash = Some(ver_hash.clone());
            if ver_sz != active.bytes || ver_hash != active.hash_hex {
                return Err(DbError::InvalidInput(format!(
                    "quarantine_to_trash copy hash mismatch: expected {}:{}, got {ver_sz}:{ver_hash}",
                    active.bytes, active.hash_hex
                )));
            }

            if let Some(hook) = hooks.after_verify_before_publish {
                hook(&tmp_path, &new_held_path);
            }

            self.reverify_expected_mount_live(
                &expected_mount,
                req.host_id,
                V11StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&root, req.new_trash_held_rel_path, false)?;
            ensure_path_contained_in_root(&root, &tmp_rel_path, true)?;

            let Some(tmp_for_pub) = active_tmp.clone() else {
                return Err(DbError::InvalidInput(
                    "missing owned temporary file record".into(),
                ));
            };
            match publish_tmp_exclusively(&tmp_for_pub, &new_held_path)? {
                PublishOutcome::Published => {
                    active_tmp = None;
                }
                PublishOutcome::AlreadyExists => {
                    active_tmp = None;
                    return Err(DbError::InvalidInput(format!(
                        "refusing quarantine_to_trash: destination '{}' appeared concurrently",
                        new_held_path.display()
                    )));
                }
            }

            let (pub_sz, pub_hash) = hash_file_with_algo(&new_held_path, active.hash_algo)?;
            observed_actual_hash = Some(pub_hash.clone());
            if pub_sz != active.bytes || pub_hash != active.hash_hex {
                return Err(DbError::InvalidInput(
                    "quarantine_to_trash published file hash mismatch".into(),
                ));
            }
            self.reverify_expected_mount_live(
                &expected_mount,
                req.host_id,
                V11StoragePolicy::ManagedWrite,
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
                hook(&old_held_path, &new_held_path);
            }

            self.reverify_expected_mount_live(
                &expected_mount,
                req.host_id,
                V11StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&root, &active.held_path, true)?;
            ensure_path_contained_in_root(&root, req.new_trash_held_rel_path, true)?;
            if is_same_physical_file(&old_held_path, &new_held_path)? {
                return Err(DbError::InvalidInput(
                    "refusing removal: old quarantine file and new trash file refer to the same physical file".into(),
                ));
            }
            let (chk_new_sz, chk_new_hash) = hash_file_with_algo(&new_held_path, active.hash_algo)?;
            if chk_new_sz != active.bytes || chk_new_hash != active.hash_hex {
                return Err(DbError::InvalidInput(
                    "refusing removal: new trash copy changed before old quarantine removal".into(),
                ));
            }
            let (chk_old_sz, chk_old_hash) = hash_file_with_algo(&old_held_path, active.hash_algo)?;
            if chk_old_sz != active.bytes || chk_old_hash != active.hash_hex {
                return Err(DbError::InvalidInput(format!(
                    "refusing removal: old quarantine entity changed externally before removal (expected {}:{}, got {chk_old_sz}:{chk_old_hash})",
                    active.bytes, active.hash_hex
                )));
            }
            Ok(())
        })();

        if let Err(err) = copy_res {
            let mut err_msg = err.to_string();
            if let Some(ref tmp) = active_tmp {
                if let Some(note) = self.safe_cleanup_owned_tmp(
                    &expected_mount,
                    req.host_id,
                    V11StoragePolicy::ManagedWrite,
                    req.identity_req,
                    false,
                    tmp,
                ) {
                    err_msg = format!("{err_msg}; {note}");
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

        let now = now_utc_ns()?;
        let mut old_removed = false;
        let commit_res = (|| -> DbResult<(i64, i64)> {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            ensure_journal_verified_pending_in_tx(&tx, journal_id, None)?;

            // Confirm the quarantine event is still open and unchanged, and destination is still unreserved.
            let still_open: bool = tx.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM retained r
                    JOIN retention_history h ON h.event_id = r.event_id
                    WHERE r.event_id = ?1
                      AND r.storage_key = ?2
                      AND r.held_path = ?3
                      AND r.content_id = ?4
                      AND h.kind = 'quarantine'
                      AND h.outcome IS NULL
                 )",
                params![
                    req.quarantine_event_id,
                    active.storage_key,
                    active.held_path,
                    active.content_id
                ],
                |r| r.get(0),
            )?;
            if !still_open {
                return Err(DbError::InvalidInput(format!(
                    "refusing quarantine_to_trash commit: event #{} is no longer active or changed concurrently",
                    req.quarantine_event_id
                )));
            }
            ensure_retention_dest_unreserved(
                &tx,
                active.storage_key,
                &active.storage_id,
                req.new_trash_held_rel_path,
            )?;
            ensure_held_path_not_shadowed_by_live_file(
                &tx,
                active.storage_key,
                &active.storage_id,
                &active.held_path,
            )?;

            fs::remove_file(&old_held_path)?;
            old_removed = true;

            if let Some(hook) = hooks.after_remove_src_before_db_commit {
                hook(&old_held_path, &new_held_path);
            }

            transition_journal_state_in_tx(
                &tx,
                journal_id,
                JournalState::Committed,
                observed_actual_hash.as_deref(),
                None,
                now,
            )?;

            close_retention_event_in_tx(
                &tx,
                req.quarantine_event_id,
                RetentionOutcome::Trashed,
                now,
            )?;

            let other_copies = count_other_present_copies(&tx, active.content_id, None)?;
            let (new_event_id, new_legacy_id) = insert_retention_and_entity_in_tx(
                &tx,
                RetentionKind::Trash,
                history.source_file,
                history.source_asset,
                active.content_id,
                active.storage_key,
                &active.storage_id,
                &history.original_path,
                &history.original_role,
                req.new_trash_held_rel_path,
                active.hash_algo,
                &active.hash_hex,
                active.bytes,
                req.reason,
                Some(other_copies == 0),
                now,
                req.expires_ns,
                &active.restore_role,
            )?;

            // Update the original placeholder `files` row from 'quarantined' -> 'trashed' ONLY if
            // it still matches exact (source_file, original_storage, original_path, content_id,
            // presence='missing', role='quarantined'). Never touches missing/reused live rows!
            if let Some(src_fid) = history.source_file {
                if let Ok(orig_sk) = resolve_storage_key(&tx, &history.storage) {
                    tx.execute(
                        "UPDATE files
                         SET role = 'trashed', updated_at = ?1
                         WHERE id = ?2
                           AND storage_key = ?3
                           AND rel_path = ?4
                           AND content_id = ?5
                           AND presence = 'missing'
                           AND role = 'quarantined'",
                        params![
                            now,
                            src_fid,
                            orig_sk,
                            history.original_path,
                            active.content_id
                        ],
                    )?;
                }
            }

            bump_v11_catalog_generation(&tx)?;
            tx.commit()?;
            Ok((new_event_id, new_legacy_id))
        })();

        match commit_res {
            Ok((new_event_id, new_legacy_id)) => Ok(QuarantineToTrashOutcome {
                dry_run: false,
                closed_quarantine_event_id: req.quarantine_event_id,
                new_trash_event_id: Some(new_event_id),
                new_trash_legacy_id: Some(new_legacy_id),
                journal_id: Some(journal_id),
                entity_unusable: None,
            }),
            Err(err) => {
                if old_removed {
                    record_d9_commit_error_preserving_verified_pending(
                        &self.conn,
                        journal_id,
                        observed_actual_hash.as_deref(),
                        &err.to_string(),
                    );
                } else {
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

    // -----------------------------------------------------------------------
    // 3. Permanently Delete Active Retained Entity
    // -----------------------------------------------------------------------

    /// Permanently delete a verified active retained file, closing `retention_history` with
    /// `outcome = 'deleted'` and removing ONLY its `retained` row.
    ///
    /// Refuses deletion if the entity/content cannot be verified (returns `EntityUnusable` with
    /// exact reason), or if it is the last surviving copy while `allow_last_copy == false`.
    pub fn permanently_delete_retained(
        &self,
        req: &DeleteRetainedRequest<'_>,
    ) -> DbResult<DeleteRetainedOutcome> {
        self.permanently_delete_retained_inner(req, &RetentionTestHooks::default())
    }

    fn permanently_delete_retained_inner(
        &self,
        req: &DeleteRetainedRequest<'_>,
        hooks: &RetentionTestHooks<'_>,
    ) -> DbResult<DeleteRetainedOutcome> {
        let active = self.get_active_retention(req.event_id)?.ok_or_else(|| {
            DbError::InvalidInput(format!(
                "no active retained entity found for event_id #{}",
                req.event_id
            ))
        })?;
        verify_content_matches_history_in_tx(
            &self.conn,
            active.content_id,
            active.hash_algo,
            &active.hash_hex,
            active.bytes,
        )?;
        ensure_no_pending_journal_for_path(&self.conn, &active.storage_id, &active.held_path, None)?;
        ensure_held_path_not_shadowed_by_live_file(
            &self.conn,
            active.storage_key,
            &active.storage_id,
            &active.held_path,
        )?;

        let (entity_status, _) = self.probe_retained_entity_live(
            &active,
            req.host_id,
            V11StoragePolicy::ManagedWrite,
            req.identity_req,
            req.dry_run,
        )?;
        if !matches!(entity_status, RetentionEntityStatus::VerifiedPresent { .. }) {
            return Ok(DeleteRetainedOutcome::EntityUnusable {
                event_id: req.event_id,
                status: entity_status,
            });
        }

        let assess = self.verify_live_for_operation(
            &active.storage_id,
            req.host_id,
            V11StoragePolicy::ManagedWrite,
            req.identity_req,
            false,
            req.dry_run,
        )?;
        let root = assess.root_path.ok_or_else(|| {
            DbError::InvalidInput(format!(
                "verified storage '{}' has no mount root on host '{}'",
                active.storage_id, req.host_id
            ))
        })?;
        let expected_mount = ExpectedMount {
            storage_id: active.storage_id.clone(),
            root_path: root.clone(),
            expected_volume_id: assess.storage.volume_id.clone(),
        };
        let held_path = ensure_path_contained_in_root(&root, &active.held_path, true)?;

        // When allow_last_copy == false, MUST live-verify an independent healthy copy on this host
        // (verified mount/volume, distinct physical file, exact size + hash). Never trust DB count alone!
        let verified_backup_copy = if !req.allow_last_copy {
            let found = self.verify_independent_live_healthy_copy(
                active.content_id,
                active.hash_algo,
                &active.hash_hex,
                active.bytes,
                &held_path,
                req.host_id,
                req.identity_req,
                req.dry_run,
            )?;
            if found.is_none() {
                return Err(DbError::InvalidInput(format!(
                    "refusing permanent delete of event #{}: no live-verified independent healthy copy of content_id #{} exists on host '{}' (allow_last_copy=false)",
                    req.event_id, active.content_id, req.host_id
                )));
            }
            found
        } else {
            None
        };

        if req.dry_run {
            return Ok(DeleteRetainedOutcome::Deleted {
                dry_run: true,
                event_id: req.event_id,
                journal_id: None,
            });
        }

        let recovery_meta = encode_d9_recovery_meta(&serde_json::json!({
            "op": "trash_delete",
            "event_id": req.event_id,
        }));
        let journal_id = self.insert_journal_entry(&JournalEntryInput {
            op_group_id: req.op_group_id.to_string(),
            op_type: JournalOpType::TrashDelete,
            state: JournalState::Planned,
            host_id: Some(req.host_id.to_string()),
            asset_id: active.asset_id,
            file_id: None,
            src_storage_id: Some(active.storage_id.clone()),
            src_rel_path: Some(active.held_path.clone()),
            dst_storage_id: Some(active.storage_id.clone()),
            dst_rel_path: Some(active.held_path.clone()),
            expected_algo: Some(active.hash_algo.as_str().to_string()),
            expected_hash: Some(active.hash_hex.clone()),
            actual_hash: Some(active.hash_hex.clone()),
            byte_size: Some(active.bytes as i64),
            error_message: Some(recovery_meta),
        })?;

        if let Some(hook) = hooks.after_planned {
            hook(&held_path, &held_path);
        }

        // Capture ALL pre-removal errors so we transition the journal to `failed` (clearing pending)
        // instead of leaving an orphaned `planned` row in `journal_pending`!
        let mut observed_hash: Option<String> = None;
        let pre_remove_res = (|| -> DbResult<String> {
            self.reverify_expected_mount_live(
                &expected_mount,
                req.host_id,
                V11StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&root, &active.held_path, true)?;
            if let Some(ref copy) = verified_backup_copy {
                self.reverify_healthy_copy_live(
                    copy,
                    active.hash_algo,
                    &active.hash_hex,
                    active.bytes,
                    &held_path,
                    req.host_id,
                    req.identity_req,
                )?;
            }
            let (chk_sz, chk_hash) = hash_file_with_algo(&held_path, active.hash_algo)?;
            observed_hash = Some(chk_hash.clone());
            if chk_sz != active.bytes || chk_hash != active.hash_hex {
                return Err(DbError::InvalidInput(format!(
                    "refusing permanent delete: held file changed before deletion (expected {}:{}, got {chk_sz}:{chk_hash})",
                    active.bytes, active.hash_hex
                )));
            }

            self.update_journal_state(
                journal_id,
                JournalState::Verified,
                Some(&chk_hash),
                None,
            )?;

            if let Some(hook) = hooks.after_verified_before_remove_src {
                hook(&held_path, &held_path);
            }

            // Re-verify mount, held entity, and independent healthy copy right before acquiring lock!
            self.reverify_expected_mount_live(
                &expected_mount,
                req.host_id,
                V11StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&root, &active.held_path, true)?;
            if let Some(ref copy) = verified_backup_copy {
                self.reverify_healthy_copy_live(
                    copy,
                    active.hash_algo,
                    &active.hash_hex,
                    active.bytes,
                    &held_path,
                    req.host_id,
                    req.identity_req,
                )?;
            }
            let (final_sz, final_hash) = hash_file_with_algo(&held_path, active.hash_algo)?;
            observed_hash = Some(final_hash.clone());
            if final_sz != active.bytes || final_hash != active.hash_hex {
                return Err(DbError::InvalidInput(format!(
                    "refusing permanent delete: held file changed right before deletion (expected {}:{}, got {final_sz}:{final_hash})",
                    active.bytes, active.hash_hex
                )));
            }
            Ok(final_hash)
        })();

        let chk_hash = match pre_remove_res {
            Ok(h) => h,
            Err(err) => {
                let _ = self.update_journal_state(
                    journal_id,
                    JournalState::Failed,
                    observed_hash.as_deref(),
                    Some(&err.to_string()),
                );
                return Err(err);
            }
        };

        let now = now_utc_ns()?;
        let mut removed = false;
        let commit_res = (|| -> DbResult<()> {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            ensure_journal_verified_pending_in_tx(&tx, journal_id, None)?;
            ensure_no_pending_journal_for_path(
                &tx,
                &active.storage_id,
                &active.held_path,
                Some(journal_id),
            )?;
            ensure_held_path_not_shadowed_by_live_file(
                &tx,
                active.storage_key,
                &active.storage_id,
                &active.held_path,
            )?;
            if let Some(ref copy) = verified_backup_copy {
                let copy_ok: bool = tx.query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM files
                        WHERE id = ?1 AND storage_key = ?2 AND rel_path = ?3
                          AND content_id = ?4 AND presence = 'present'
                          AND role NOT IN ('deleted', 'trashed', 'quarantined')
                          AND NOT EXISTS (SELECT 1 FROM journal_pending p WHERE p.file_id = files.id)
                     )",
                    params![copy.file_id, copy.storage_key, copy.rel_path, active.content_id],
                    |r| r.get(0),
                )?;
                if !copy_ok {
                    return Err(DbError::InvalidInput(format!(
                        "refusing permanent delete: verified independent copy #{} changed or became pending in catalog",
                        copy.file_id
                    )));
                }
            }
            fs::remove_file(&held_path)?;
            removed = true;

            if let Some(hook) = hooks.after_remove_src_before_db_commit {
                hook(&held_path, &held_path);
            }

            transition_journal_state_in_tx(
                &tx,
                journal_id,
                JournalState::Committed,
                Some(&chk_hash),
                None,
                now,
            )?;
            close_retention_event_in_tx(&tx, req.event_id, RetentionOutcome::Deleted, now)?;
            if let Some(cur_aid) = resolve_current_asset_for_content(&tx, active.content_id)? {
                let _ = recompute_asset_metadata_in_tx(&tx, cur_aid, true)?;
            }
            bump_v11_catalog_generation(&tx)?;
            tx.commit()?;
            Ok(())
        })();

        match commit_res {
            Ok(()) => Ok(DeleteRetainedOutcome::Deleted {
                dry_run: false,
                event_id: req.event_id,
                journal_id: Some(journal_id),
            }),
            Err(err) => {
                if removed {
                    record_d9_commit_error_preserving_verified_pending(
                        &self.conn,
                        journal_id,
                        Some(&chk_hash),
                        &err.to_string(),
                    );
                } else {
                    let _ = self.update_journal_state(
                        journal_id,
                        JournalState::Failed,
                        Some(&chk_hash),
                        Some(&err.to_string()),
                    );
                }
                Err(err)
            }
        }
    }

    // -----------------------------------------------------------------------
    // 4. Safe Entity-Verified Restore with Explicit Conflict Choice
    // -----------------------------------------------------------------------

    /// Inspect destination conflicts (both catalog and disk) for restoring `active` into
    /// `(dst_sk, dst_root, dst_rel_path)`.
    ///
    /// Returns `Ok(CatalogDestPlan)` if completely conflict-free, or `Err(reasons)` listing every
    /// detected conflict so the caller can present them and require an explicit choice.
    #[allow(clippy::too_many_arguments)]
    fn inspect_restore_destination_conflicts(
        conn: &rusqlite::Connection,
        active: &ActiveRetentionRow,
        is_original_target: bool,
        held_path: &Path,
        dst_sk: i64,
        dst_root: &Path,
        dst_rel_path: &str,
    ) -> DbResult<Result<CatalogDestPlan, Vec<RestoreConflictReason>>> {
        let mut reasons = Vec::new();
        let dst_path = ensure_path_contained_in_root(dst_root, dst_rel_path, false)?;

        // 1. Same physical file as held entity (hard link / case alias / storage alias).
        if is_same_physical_file(held_path, &dst_path)? {
            reasons.push(RestoreConflictReason::SamePhysicalFileAsHeld);
        }

        // 1b. Active `retained` reservation check on the destination storage (including unobserved
        //     or missing held paths of OTHER events, Unicode case-insensitively).
        if let Some((ev_id, reserved_held)) =
            find_retained_reservation(conn, dst_sk, dst_rel_path)?
        {
            reasons.push(RestoreConflictReason::RetainedPathReserved {
                event_id: ev_id,
                held_path: reserved_held,
            });
        }

        // 2. Case-insensitive path collision in catalog on the same storage (Unicode-aware).
        if let Some(existing_path) =
            find_case_insensitive_file_collision(conn, dst_sk, dst_rel_path)?
        {
            reasons.push(RestoreConflictReason::CaseInsensitivePathCollision { existing_path });
        }

        // 3. Exact disk existence check (NEVER auto-overwrite, even for identical content!).
        if dst_path.try_exists()? && !reasons.contains(&RestoreConflictReason::SamePhysicalFileAsHeld) {
            let (dst_sz, dst_hash) = hash_file_with_algo(&dst_path, active.hash_algo)?;
            if dst_sz == active.bytes && dst_hash == active.hash_hex {
                reasons.push(RestoreConflictReason::DiskSameContentDistinctFile);
            } else {
                reasons.push(RestoreConflictReason::DiskDifferingContent {
                    actual_size: dst_sz,
                    actual_hash: dst_hash,
                });
            }
        }

        // 4. Exact catalog `(dst_sk, dst_rel_path)` check (B7 `restore_plan` rules).
        let cat_row: Option<(i64, Option<i64>, String, String)> = conn
            .query_row(
                "SELECT id, content_id, presence, role
                 FROM files
                 WHERE storage_key = ?1 AND rel_path = ?2",
                params![dst_sk, dst_rel_path],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;

        let plan = match cat_row {
            None => CatalogDestPlan::Unregistered,
            Some((fid, cid_opt, presence, role)) => {
                let is_matching_placeholder = is_original_target
                    && Some(fid) == active.source_file
                    && cid_opt == Some(active.content_id)
                    && presence == "missing"
                    && role == active.kind.placeholder_file_role();
                if is_matching_placeholder {
                    CatalogDestPlan::Placeholder { file_id: fid }
                } else if !dst_path.try_exists()? {
                    reasons.push(RestoreConflictReason::CatalogRowOnly {
                        existing_file_id: fid,
                        existing_content_id: cid_opt,
                        existing_presence: presence,
                    });
                    CatalogDestPlan::Unregistered
                } else {
                    reasons.push(RestoreConflictReason::CatalogOccupiedByOther {
                        existing_file_id: fid,
                        existing_content_id: cid_opt,
                    });
                    CatalogDestPlan::Unregistered
                }
            }
        };

        if reasons.is_empty() {
            Ok(Ok(plan))
        } else {
            Ok(Err(reasons))
        }
    }

    /// Safely restore an active retained file (Trash or Quarantine) after verifying the live held
    /// entity, resolving current `asset_contents` membership + `restore_role`, and checking all
    /// destination conflicts without ever auto-overwriting.
    pub fn restore_retained(
        &self,
        req: &RestoreRetainedRequest<'_>,
    ) -> DbResult<RestoreRetainedOutcome> {
        self.restore_retained_inner(req, &RetentionTestHooks::default())
    }

    fn restore_retained_inner(
        &self,
        req: &RestoreRetainedRequest<'_>,
        hooks: &RetentionTestHooks<'_>,
    ) -> DbResult<RestoreRetainedOutcome> {
        if req.conflict_choice == RestoreConflictChoice::Cancel {
            return Ok(RestoreRetainedOutcome::Cancelled {
                event_id: req.event_id,
            });
        }

        let active = self.get_active_retention(req.event_id)?.ok_or_else(|| {
            DbError::InvalidInput(format!(
                "no active retained entity found for event_id #{}",
                req.event_id
            ))
        })?;
        verify_content_matches_history_in_tx(
            &self.conn,
            active.content_id,
            active.hash_algo,
            &active.hash_hex,
            active.bytes,
        )?;

        // Step A: Verify live held entity (must be writable because restore removes held copy on commit).
        let (entity_status, _) = self.probe_retained_entity_live(
            &active,
            req.host_id,
            V11StoragePolicy::ManagedWrite,
            req.identity_req,
            req.dry_run,
        )?;
        if !matches!(entity_status, RetentionEntityStatus::VerifiedPresent { .. }) {
            return Ok(RestoreRetainedOutcome::EntityUnusable {
                event_id: req.event_id,
                status: entity_status,
            });
        }

        let held_assess = self.verify_live_for_operation(
            &active.storage_id,
            req.host_id,
            V11StoragePolicy::ManagedWrite,
            req.identity_req,
            false,
            req.dry_run,
        )?;
        let held_root = held_assess.root_path.ok_or_else(|| {
            DbError::InvalidInput(format!(
                "verified held storage '{}' has no mount root on host '{}'",
                active.storage_id, req.host_id
            ))
        })?;
        let held_expected = ExpectedMount {
            storage_id: active.storage_id.clone(),
            root_path: held_root.clone(),
            expected_volume_id: held_assess.storage.volume_id.clone(),
        };
        let held_path = ensure_path_contained_in_root(&held_root, &active.held_path, true)?;

        // Step B: Resolve target destination (original path or caller's explicit alternate path).
        let (dst_storage_id, dst_rel_path, is_original_target) = match &req.conflict_choice {
            RestoreConflictChoice::RequireExplicitChoice => (
                active.original_storage.clone(),
                active.original_path.clone(),
                true,
            ),
            RestoreConflictChoice::RestoreToAlternate {
                dst_storage_id,
                dst_rel_path,
            } => (
                dst_storage_id.clone(),
                dst_rel_path.clone(),
                dst_storage_id == &active.original_storage
                    && dst_rel_path == &active.original_path,
            ),
            RestoreConflictChoice::Cancel => unreachable!(),
        };

        // Always validate both DB-sourced and user-supplied destination rel_paths + containment!
        validate_safe_rel_path(&dst_rel_path)?;
        ensure_no_pending_journal_for_path(&self.conn, &active.storage_id, &active.held_path, None)?;
        ensure_held_path_not_shadowed_by_live_file(
            &self.conn,
            active.storage_key,
            &active.storage_id,
            &active.held_path,
        )?;
        ensure_no_pending_journal_for_path(&self.conn, &dst_storage_id, &dst_rel_path, None)?;
        let dst_assess = self.verify_live_for_operation(
            &dst_storage_id,
            req.host_id,
            V11StoragePolicy::ManagedWrite,
            req.identity_req,
            false,
            req.dry_run,
        )?;
        let dst_root = dst_assess.root_path.ok_or_else(|| {
            DbError::InvalidInput(format!(
                "verified destination storage '{dst_storage_id}' has no mount root on host '{}'",
                req.host_id
            ))
        })?;
        let dst_sk = resolve_storage_key(&self.conn, &dst_storage_id)?;
        let dst_expected = ExpectedMount {
            storage_id: dst_storage_id.clone(),
            root_path: dst_root.clone(),
            expected_volume_id: dst_assess.storage.volume_id.clone(),
        };
        let dst_path = ensure_path_contained_in_root(&dst_root, &dst_rel_path, false)?;

        // Inspect all catalog & disk conflicts; NEVER auto-overwrite!
        let initial_plan = match Self::inspect_restore_destination_conflicts(
            &self.conn,
            &active,
            is_original_target,
            &held_path,
            dst_sk,
            &dst_root,
            &dst_rel_path,
        )? {
            Ok(plan) => plan,
            Err(reasons) => {
                return Ok(RestoreRetainedOutcome::Conflict {
                    event_id: req.event_id,
                    dst_storage_id,
                    dst_rel_path,
                    reasons,
                });
            }
        };

        check_free_space(
            &dst_root,
            &dst_storage_id,
            active.bytes,
            req.min_free_bytes,
            req.available_bytes_override,
        )?;

        // Resolve current Asset ownership from live `asset_contents` (never trust historical source_asset alone).
        let current_asset_id = resolve_current_asset_for_content(&self.conn, active.content_id)?;

        if req.dry_run {
            return Ok(RestoreRetainedOutcome::Restored {
                dry_run: true,
                event_id: req.event_id,
                restored_file_id: match initial_plan {
                    CatalogDestPlan::Placeholder { file_id } => Some(file_id),
                    CatalogDestPlan::Unregistered => None,
                },
                asset_id: current_asset_id,
                dst_storage_id,
                dst_rel_path,
                restore_role: active.restore_role,
                journal_id: None,
            });
        }

        // Step C: Execute under D10a journal with full mount/permission/content re-verification.
        let op_type = match active.kind {
            RetentionKind::Trash => JournalOpType::TrashRestore,
            RetentionKind::Quarantine => JournalOpType::Restore,
        };
        let recovery_meta = encode_d9_recovery_meta(&serde_json::json!({
            "op": op_type.as_str(),
            "event_id": req.event_id,
            "dst_storage_id": dst_storage_id,
            "dst_rel_path": dst_rel_path,
            "restore_role": active.restore_role,
        }));
        let journal_id = self.insert_journal_entry(&JournalEntryInput {
            op_group_id: req.op_group_id.to_string(),
            op_type,
            state: JournalState::Planned,
            host_id: Some(req.host_id.to_string()),
            asset_id: current_asset_id,
            file_id: None,
            src_storage_id: Some(active.storage_id.clone()),
            src_rel_path: Some(active.held_path.clone()),
            dst_storage_id: Some(dst_storage_id.clone()),
            dst_rel_path: Some(dst_rel_path.clone()),
            expected_algo: Some(active.hash_algo.as_str().to_string()),
            expected_hash: Some(active.hash_hex.clone()),
            actual_hash: None,
            byte_size: Some(active.bytes as i64),
            error_message: Some(recovery_meta),
        })?;

        if let Some(hook) = hooks.after_planned {
            hook(&held_root, &dst_root);
        }

        let mut observed_actual_hash: Option<String> = None;
        let mut active_tmp: Option<OwnedTmpFile> = None;
        let copy_and_verify_res = (|| -> DbResult<()> {
            self.reverify_expected_mount_live(
                &held_expected,
                req.host_id,
                V11StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            self.reverify_expected_mount_live(
                &dst_expected,
                req.host_id,
                V11StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&held_root, &active.held_path, true)?;
            ensure_path_contained_in_root(&dst_root, &dst_rel_path, false)?;

            // Re-check conflicts after Planned (guards against another process creating dst after selection).
            if let Err(reasons) = Self::inspect_restore_destination_conflicts(
                &self.conn,
                &active,
                is_original_target,
                &held_path,
                dst_sk,
                &dst_root,
                &dst_rel_path,
            )? {
                return Err(DbError::InvalidInput(format!(
                    "refusing restore: destination conflict appeared after planning ({reasons:?})"
                )));
            }

            if let Some(parent) = dst_path.parent() {
                fs::create_dir_all(parent)?;
            }
            ensure_path_contained_in_root(&dst_root, &dst_rel_path, false)?;

            let tmp_name = format!(".wingpv-tmp-{}-{}", journal_id, Uuid::now_v7());
            let tmp_rel_path = make_tmp_rel_path(&dst_rel_path, &tmp_name);
            let tmp_path = ensure_path_contained_in_root(&dst_root, &tmp_rel_path, false)?;
            let copy_out =
                stream_copy_to_tmp(&held_path, &tmp_path, hooks.force_tmp_identity_none);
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

            self.reverify_expected_mount_live(
                &dst_expected,
                req.host_id,
                V11StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&dst_root, &tmp_rel_path, true)?;

            let (ver_sz, ver_hash) = hash_file_with_algo(&tmp_path, active.hash_algo)?;
            observed_actual_hash = Some(ver_hash.clone());
            if ver_sz != active.bytes || ver_hash != active.hash_hex {
                return Err(DbError::InvalidInput(format!(
                    "restore copy verification hash mismatch: expected {}:{}, got {ver_sz}:{ver_hash}",
                    active.bytes, active.hash_hex
                )));
            }

            if let Some(hook) = hooks.after_verify_before_publish {
                hook(&tmp_path, &dst_path);
            }

            self.reverify_expected_mount_live(
                &dst_expected,
                req.host_id,
                V11StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&dst_root, &dst_rel_path, false)?;
            ensure_path_contained_in_root(&dst_root, &tmp_rel_path, true)?;
            ensure_path_contained_in_root(&held_root, &active.held_path, true)?;

            let Some(tmp_for_pub) = active_tmp.clone() else {
                return Err(DbError::InvalidInput(
                    "missing owned temporary file record before restore publish".into(),
                ));
            };
            match publish_tmp_exclusively(&tmp_for_pub, &dst_path)? {
                PublishOutcome::Published => {
                    active_tmp = None;
                }
                PublishOutcome::AlreadyExists => {
                    active_tmp = None;
                    // Another process created destination right before publish -> preserve BOTH!
                    return Err(DbError::InvalidInput(format!(
                        "refusing restore: concurrent destination conflict at '{}' (both held entity and destination preserved)",
                        dst_path.display()
                    )));
                }
            }

            if let Some(hook) = hooks.after_publish_before_verified {
                hook(&held_path, &dst_path);
            }

            ensure_path_contained_in_root(&dst_root, &dst_rel_path, true)?;
            if is_same_physical_file(&held_path, &dst_path)? {
                return Err(DbError::InvalidInput(
                    "refusing restore: published destination is the same physical file as held entity"
                        .into(),
                ));
            }
            let (pub_sz, pub_hash) = hash_file_with_algo(&dst_path, active.hash_algo)?;
            observed_actual_hash = Some(pub_hash.clone());
            if pub_sz != active.bytes || pub_hash != active.hash_hex {
                return Err(DbError::InvalidInput(format!(
                    "restore published destination hash mismatch: expected {}:{}, got {pub_sz}:{pub_hash}",
                    active.bytes, active.hash_hex
                )));
            }

            self.reverify_expected_mount_live(
                &held_expected,
                req.host_id,
                V11StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            self.reverify_expected_mount_live(
                &dst_expected,
                req.host_id,
                V11StoragePolicy::ManagedWrite,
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
                hook(&held_root, &dst_root);
            }

            // Re-verify BOTH mounts, write permissions, path containment, and content hashes
            // right before acquiring the commit lock and removing the held entity!
            self.reverify_expected_mount_live(
                &held_expected,
                req.host_id,
                V11StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            self.reverify_expected_mount_live(
                &dst_expected,
                req.host_id,
                V11StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&held_root, &active.held_path, true)?;
            ensure_path_contained_in_root(&dst_root, &dst_rel_path, true)?;
            if is_same_physical_file(&held_path, &dst_path)? {
                return Err(DbError::InvalidInput(
                    "refusing held removal: held entity and destination are the same physical file"
                        .into(),
                ));
            }
            let (final_dst_sz, final_dst_hash) = hash_file_with_algo(&dst_path, active.hash_algo)?;
            observed_actual_hash = Some(final_dst_hash.clone());
            if final_dst_sz != active.bytes || final_dst_hash != active.hash_hex {
                return Err(DbError::InvalidInput(
                    "refusing held removal: restored destination changed before held removal"
                        .into(),
                ));
            }
            let (final_held_sz, final_held_hash) =
                hash_file_with_algo(&held_path, active.hash_algo)?;
            if final_held_sz != active.bytes || final_held_hash != active.hash_hex {
                return Err(DbError::InvalidInput(
                    "refusing held removal: held entity changed externally before removal".into(),
                ));
            }
            Ok(())
        })();

        if let Err(err) = copy_and_verify_res {
            let mut err_msg = err.to_string();
            if let Some(ref tmp) = active_tmp {
                if let Some(note) = self.safe_cleanup_owned_tmp(
                    &dst_expected,
                    req.host_id,
                    V11StoragePolicy::ManagedWrite,
                    req.identity_req,
                    false,
                    tmp,
                ) {
                    err_msg = format!("{err_msg}; {note}");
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

        // Step D: Single IMMEDIATE write transaction covering held removal + journal commit +
        // conditional `files` registration/update + closing `retention_history`/`retained` +
        // Asset representative recomputation + catalog_generation bump.
        let now = now_utc_ns()?;
        let (file_name, file_stem, ext) = split_rel_path_parts(&dst_rel_path);
        let dst_mtime_ns = fs::metadata(&dst_path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
            .unwrap_or(now);

        let mut held_removed = false;
        let commit_res = (|| -> DbResult<(i64, Option<i64>)> {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            ensure_journal_verified_pending_in_tx(&tx, journal_id, None)?;

            // Confirm `retained` row is still active and unchanged.
            let live_retained: Option<(i64, String)> = tx
                .query_row(
                    "SELECT r.content_id, r.restore_role
                     FROM retained r
                     JOIN retention_history h ON h.event_id = r.event_id
                     WHERE r.event_id = ?1 AND h.outcome IS NULL",
                    params![req.event_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((live_cid, live_restore_role)) = live_retained else {
                return Err(DbError::InvalidInput(format!(
                    "refusing restore commit: event #{} is no longer active",
                    req.event_id
                )));
            };
            if live_cid != active.content_id {
                return Err(DbError::InvalidInput(format!(
                    "refusing restore commit: event #{} content_id changed concurrently",
                    req.event_id
                )));
            }
            ensure_held_path_not_shadowed_by_live_file(
                &tx,
                active.storage_key,
                &active.storage_id,
                &active.held_path,
            )?;

            // Re-check BOTH `retained` reservations and `files` catalog inside the IMMEDIATE lock (Unicode-aware)!
            if let Some((ev_id, held)) = find_retained_reservation(&tx, dst_sk, &dst_rel_path)? {
                return Err(DbError::InvalidInput(format!(
                    "refusing restore commit: destination '{dst_storage_id}:{dst_rel_path}' is reserved by active retained event #{ev_id} ('{held}')"
                )));
            }
            if let Some(other) = find_case_insensitive_file_collision(&tx, dst_sk, &dst_rel_path)? {
                return Err(DbError::InvalidInput(format!(
                    "refusing restore commit: case-insensitive catalog collision with '{other}'"
                )));
            }
            let cat_row: Option<(i64, Option<i64>, String, String)> = tx
                .query_row(
                    "SELECT id, content_id, presence, role
                     FROM files
                     WHERE storage_key = ?1 AND rel_path = ?2",
                    params![dst_sk, dst_rel_path],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?;
            let tx_plan = match cat_row {
                None => CatalogDestPlan::Unregistered,
                Some((fid, cid_opt, presence, role))
                    if is_original_target
                        && Some(fid) == active.source_file
                        && cid_opt == Some(active.content_id)
                        && presence == "missing"
                        && role == active.kind.placeholder_file_role() =>
                {
                    CatalogDestPlan::Placeholder { file_id: fid }
                }
                Some((fid, cid_opt, presence, role)) => {
                    return Err(DbError::InvalidInput(format!(
                        "refusing restore commit: catalog path '{dst_storage_id}:{dst_rel_path}' is occupied by file #{fid} (content_id={cid_opt:?}, presence='{presence}', role='{role}')"
                    )));
                }
            };

            fs::remove_file(&held_path)?;
            held_removed = true;

            if let Some(hook) = hooks.after_remove_src_before_db_commit {
                hook(&held_root, &dst_root);
            }

            transition_journal_state_in_tx(
                &tx,
                journal_id,
                JournalState::Committed,
                observed_actual_hash.as_deref(),
                None,
                now,
            )?;

            // Resolve CURRENT asset ownership inside the commit transaction (reflects any prior merge).
            let tx_asset_id = resolve_current_asset_for_content(&tx, active.content_id)?;
            let restored_file_id = match tx_plan {
                CatalogDestPlan::Placeholder { file_id } => {
                    let affected = tx.execute(
                        "UPDATE files
                         SET asset_id = ?1,
                             role = ?2,
                             presence = 'present',
                             byte_size = ?3,
                             mtime_ns = ?4,
                             updated_at = ?5,
                             last_seen_at = ?5,
                             last_verified_at = ?5
                         WHERE id = ?6
                           AND storage_key = ?7
                           AND rel_path = ?8
                           AND content_id = ?9
                           AND presence = 'missing'
                           AND role = ?10",
                        params![
                            tx_asset_id,
                            live_restore_role,
                            active.bytes as i64,
                            dst_mtime_ns,
                            now,
                            file_id,
                            dst_sk,
                            dst_rel_path,
                            active.content_id,
                            active.kind.placeholder_file_role(),
                        ],
                    )?;
                    if affected != 1 {
                        return Err(DbError::InvalidInput(format!(
                            "refusing restore commit: conditional placeholder update affected {affected} row(s) for file #{file_id}"
                        )));
                    }
                    file_id
                }
                CatalogDestPlan::Unregistered => {
                    tx.execute(
                        "INSERT INTO files (
                            storage_key, rel_path, file_name, file_stem, ext,
                            byte_size, mtime_ns, ctime_ns, content_id, asset_id,
                            role, presence, created_at, updated_at, last_seen_at, last_verified_at
                         ) VALUES (
                            ?1, ?2, ?3, ?4, ?5,
                            ?6, ?7, NULL, ?8, ?9,
                            ?10, 'present', ?11, ?11, ?11, ?11
                         )",
                        params![
                            dst_sk,
                            dst_rel_path,
                            file_name,
                            file_stem,
                            ext,
                            active.bytes as i64,
                            dst_mtime_ns,
                            active.content_id,
                            tx_asset_id,
                            live_restore_role,
                            now,
                        ],
                    )?;
                    tx.last_insert_rowid()
                }
            };

            close_retention_event_in_tx(&tx, req.event_id, RetentionOutcome::Restored, now)?;

            if let Some(aid) = tx_asset_id {
                let _ = recompute_asset_metadata_in_tx(&tx, aid, true)?;
            }
            bump_v11_catalog_generation(&tx)?;
            tx.commit()?;
            Ok((restored_file_id, tx_asset_id))
        })();

        match commit_res {
            Ok((restored_file_id, final_asset_id)) => Ok(RestoreRetainedOutcome::Restored {
                dry_run: false,
                event_id: req.event_id,
                restored_file_id: Some(restored_file_id),
                asset_id: final_asset_id,
                dst_storage_id,
                dst_rel_path,
                restore_role: active.restore_role,
                journal_id: Some(journal_id),
            }),
            Err(err) => {
                if held_removed {
                    record_d9_commit_error_preserving_verified_pending(
                        &self.conn,
                        journal_id,
                        observed_actual_hash.as_deref(),
                        &err.to_string(),
                    );
                } else {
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
    use tempfile::tempdir;
    use wing_photovault_core::config::StorageConfig;
    use wing_photovault_core::model::{
        AccessMode, BackupMode, ExtractedMetadata, FileRole, MediaKind, MediaType, StorageTier,
    };
    use wing_photovault_core::volume::VOLUME_ID_FILENAME;

    use crate::model::UpsertFileInput;

    fn write_marker(root: &Path, vid: &str) {
        fs::create_dir_all(root).unwrap();
        fs::write(root.join(VOLUME_ID_FILENAME), format!("{vid}\n")).unwrap();
    }

    #[allow(clippy::too_many_arguments)]
    fn seed_storage(
        db: &V11Database,
        host_id: &str,
        id: &str,
        root: &Path,
        tier: StorageTier,
        access_mode: AccessMode,
        backup_mode: BackupMode,
        vid: &str,
    ) -> i64 {
        write_marker(root, vid);
        let cfg = StorageConfig {
            id: id.to_string(),
            root: root.to_path_buf(),
            media: MediaType::Nvme,
            tier,
            access_mode,
            backup_mode,
            failure_domain: Some(format!("dom-{id}")),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: Some(vid.to_string()),
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        let sk = db.upsert_storage_config(&cfg, false).unwrap();
        db.upsert_storage_mount(id, host_id, root).unwrap();
        sk
    }

    fn seed_file(
        db: &V11Database,
        storage_id: &str,
        root: &Path,
        rel_path: &str,
        bytes: &[u8],
        camera_model: Option<&str>,
    ) -> (i64, i64, i64, String) {
        let full = root.join(rel_path);
        if let Some(p) = full.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(&full, bytes).unwrap();
        let (sz, hash) = hash_file_with_algo(&full, HashAlgorithm::Blake3).unwrap();
        let (file_name, file_stem, ext) = split_rel_path_parts(rel_path);
        let run_id = db.start_scan_run(storage_id, "full").unwrap();
        let metadata = camera_model.map(|cam| ExtractedMetadata {
            extractor: "test".into(),
            captured_at: Some("2026-06-01T12:00:00".into()),
            captured_subsec: None,
            captured_offset_minutes: Some(540),
            capture_time_origin: None,
            camera_make: Some("Canon".into()),
            camera_model: Some(cam.into()),
            camera_serial: None,
            lens_model_raw: None,
            lens_model: None,
            focal_length_mm: Some(50.0),
            focal_length_35mm: Some(50.0),
            f_number: Some(1.8),
            shutter_speed_s: Some(0.01),
            shutter_speed_str: Some("1/100".into()),
            iso: Some(100),
            exposure_bias: None,
            width: Some(6000),
            height: Some(4000),
            orientation: Some(1),
            gps_lat: None,
            gps_lon: None,
            duration_ms: None,
            fps: None,
            raw_json: None,
        });
        db.upsert_scanned_batch(
            &[UpsertFileInput {
                storage_id: storage_id.into(),
                rel_path: rel_path.into(),
                file_name,
                file_stem,
                ext,
                byte_size: sz,
                mtime_ns: 1_700_000_000_000_000_000,
                ctime_ns: None,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: hash.clone(),
                partial_hash: None,
                media_kind: MediaKind::Image,
                format: "jpg".into(),
                role: FileRole::Original,
                metadata,
            }],
            run_id,
        )
        .unwrap();
        let sk = resolve_storage_key(&db.conn, storage_id).unwrap();
        let (fid, cid, aid): (i64, i64, i64) = db
            .conn
            .query_row(
                "SELECT id, content_id, asset_id FROM files WHERE storage_key = ?1 AND rel_path = ?2",
                params![sk, rel_path],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        (fid, cid, aid, hash)
    }

    #[test]
    fn d9_1_history_and_entity_separation_same_legacy_id_and_quarantine_to_trash() {
        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let db = V11Database::create_in_memory().unwrap();
        db.upsert_host("pc-1", "Main PC", "windows").unwrap();
        seed_storage(
            &db,
            "pc-1",
            "hot_1",
            &hot_root,
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            "vol-hot-1",
        );

        let (fid_t, _, _, _) =
            seed_file(&db, "hot_1", &hot_root, "2026/t1.jpg", b"trash-one", None);
        let (fid_q, _, _, _) =
            seed_file(&db, "hot_1", &hot_root, "2026/q1.jpg", b"quarantine-one", None);

        // dry_run=true MUST perform ZERO DB writes and create NO directories!
        let changes_before_dry = db.conn.total_changes();
        let dry_res = db
            .put_to_retention(&PutToRetentionRequest {
                op_group_id: "dry-put",
                host_id: "pc-1",
                file_id: fid_t,
                kind: RetentionKind::Trash,
                held_rel_path: ".trash/2026/t1.jpg",
                reason: "user delete",
                expires_ns: Some(2_000_000_000_000_000_000),
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: true,
            })
            .unwrap();
        assert!(dry_res.dry_run);
        assert_eq!(db.conn.total_changes(), changes_before_dry);
        assert!(!hot_root.join(".trash").exists());

        // Real Trash #1 and Quarantine #1 share legacy_id = 1 across distinct kinds!
        let out_t = db
            .put_to_retention(&PutToRetentionRequest {
                op_group_id: "put-t1",
                host_id: "pc-1",
                file_id: fid_t,
                kind: RetentionKind::Trash,
                held_rel_path: ".trash/2026/t1.jpg",
                reason: "user delete",
                expires_ns: Some(2_000_000_000_000_000_000),
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap();
        let out_q = db
            .put_to_retention(&PutToRetentionRequest {
                op_group_id: "put-q1",
                host_id: "pc-1",
                file_id: fid_q,
                kind: RetentionKind::Quarantine,
                held_rel_path: ".quarantine/2026/q1.jpg",
                reason: "duplicate",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap();
        assert_eq!(out_t.legacy_id, Some(1));
        assert_eq!(out_q.legacy_id, Some(1));

        let hist_t = db
            .get_retention_history_by_legacy_id(RetentionKind::Trash, 1)
            .unwrap()
            .unwrap();
        let hist_q = db
            .get_retention_history_by_legacy_id(RetentionKind::Quarantine, 1)
            .unwrap()
            .unwrap();
        assert_ne!(hist_t.event_id, hist_q.event_id);
        assert_eq!(hist_t.original_path, "2026/t1.jpg");
        assert_eq!(hist_q.original_path, "2026/q1.jpg");

        // Exactly 1 `retained` row per active event, initialized with `observation = 'unknown'`.
        let active_all = db.list_active_retentions(None).unwrap();
        assert_eq!(active_all.len(), 2);
        assert!(active_all
            .iter()
            .all(|r| r.observation == RetentionObservation::Unknown));

        // Quarantine -> Trash closes Quarantine (`outcome = 'trashed'`, removes old retained)
        // and opens Trash legacy_id = 2 with initial `observation = 'unknown'`.
        let q2t = db
            .move_quarantine_to_trash(&QuarantineToTrashRequest {
                op_group_id: "q2t-1",
                host_id: "pc-1",
                quarantine_event_id: hist_q.event_id,
                new_trash_held_rel_path: ".trash/2026/q1.jpg",
                reason: "moved from quarantine",
                expires_ns: Some(2_000_000_000_000_000_000),
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap();
        assert_eq!(q2t.new_trash_legacy_id, Some(2));
        let closed_q = db.get_retention_history(hist_q.event_id).unwrap().unwrap();
        assert_eq!(closed_q.outcome, Some(RetentionOutcome::Trashed));
        assert!(db.get_active_retention(hist_q.event_id).unwrap().is_none());
        let new_t_event_id = q2t.new_trash_event_id.unwrap();
        let new_t_active = db.get_active_retention(new_t_event_id).unwrap().unwrap();
        assert_eq!(new_t_active.observation, RetentionObservation::Unknown);

        // Re-running quarantine_to_trash on the closed event MUST be rejected (no dup, no reuse)!
        assert!(db
            .move_quarantine_to_trash(&QuarantineToTrashRequest {
                op_group_id: "q2t-rerun",
                host_id: "pc-1",
                quarantine_event_id: hist_q.event_id,
                new_trash_held_rel_path: ".trash/2026/q1_dup.jpg",
                reason: "rerun",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .is_err());

        // Permanently delete Trash #1 (with allow_last_copy=true): removes retained, keeps history!
        let del = db
            .permanently_delete_retained(&DeleteRetainedRequest {
                op_group_id: "del-t1",
                host_id: "pc-1",
                event_id: hist_t.event_id,
                allow_last_copy: true,
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap();
        assert!(matches!(del, DeleteRetainedOutcome::Deleted { dry_run: false, .. }));
        assert!(db.get_active_retention(hist_t.event_id).unwrap().is_none());
        let hist_t_after = db.get_retention_history(hist_t.event_id).unwrap().unwrap();
        assert_eq!(hist_t_after.outcome, Some(RetentionOutcome::Deleted));
        assert!(hist_t_after.deleted.is_some());
        assert_eq!(hist_t_after.original_path, "2026/t1.jpg");
        assert!(!hot_root.join(".trash/2026/t1.jpg").exists());
    }

    #[test]
    fn d9_2_source_file_id_and_path_reuse_plus_merged_asset_membership() {
        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let db = V11Database::create_in_memory().unwrap();
        db.upsert_host("pc-1", "Main PC", "windows").unwrap();
        seed_storage(
            &db,
            "pc-1",
            "hot_1",
            &hot_root,
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            "vol-hot-1",
        );

        // (a) Source File ID deleted after retention -> restores cleanly as new `files` row
        //     without relying on historical `source_file`, preserving history snapshot.
        let (fid_gone, cid_gone, aid_gone, _) =
            seed_file(&db, "hot_1", &hot_root, "2026/gone.jpg", b"gone-payload", None);
        let ev_gone = db
            .put_to_retention(&PutToRetentionRequest {
                op_group_id: "put-gone",
                host_id: "pc-1",
                file_id: fid_gone,
                kind: RetentionKind::Trash,
                held_rel_path: ".trash/2026/gone.jpg",
                reason: "test",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap()
            .event_id
            .unwrap();
        db.conn
            .execute("DELETE FROM files WHERE id = ?1", params![fid_gone])
            .unwrap();

        let res_gone = db
            .restore_retained(&RestoreRetainedRequest {
                op_group_id: "rest-gone",
                host_id: "pc-1",
                event_id: ev_gone,
                conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap();
        let RestoreRetainedOutcome::Restored {
            restored_file_id: Some(new_fid),
            asset_id: restored_aid,
            restore_role,
            ..
        } = res_gone
        else {
            panic!("expected Restored, got {res_gone:?}");
        };
        assert_ne!(new_fid, fid_gone);
        assert_eq!(restored_aid, Some(aid_gone));
        assert_eq!(restore_role, "original");
        assert_eq!(fs::read(hot_root.join("2026/gone.jpg")).unwrap(), b"gone-payload");
        let h_gone = db.get_retention_history(ev_gone).unwrap().unwrap();
        assert_eq!(h_gone.source_file, Some(fid_gone));
        assert_eq!(h_gone.source_content, Some(cid_gone));

        // (b) Original path reused by a DIFFERENT file (same path, different content_id):
        //     restore MUST report conflict and leave the live file & history snapshot untouched!
        let (fid_reused, _, _, _) =
            seed_file(&db, "hot_1", &hot_root, "2026/reused.jpg", b"old-reused-bytes", None);
        let ev_reused = db
            .put_to_retention(&PutToRetentionRequest {
                op_group_id: "put-reused",
                host_id: "pc-1",
                file_id: fid_reused,
                kind: RetentionKind::Quarantine,
                held_rel_path: ".quarantine/2026/reused.jpg",
                reason: "dup",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap()
            .event_id
            .unwrap();
        let (live_new_fid, live_new_cid, _, _) =
            seed_file(&db, "hot_1", &hot_root, "2026/reused.jpg", b"brand-new-live-photo", None);
        let conf = db
            .restore_retained(&RestoreRetainedRequest {
                op_group_id: "rest-reused",
                host_id: "pc-1",
                event_id: ev_reused,
                conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap();
        assert!(matches!(conf, RestoreRetainedOutcome::Conflict { .. }), "got {conf:?}");
        assert_eq!(fs::read(hot_root.join("2026/reused.jpg")).unwrap(), b"brand-new-live-photo");
        let cur_cid: i64 = db
            .conn
            .query_row("SELECT content_id FROM files WHERE id = ?1", params![live_new_fid], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(cur_cid, live_new_cid);

        // (c) Asset merged while retained: `retained.asset_id` cascades to target Asset, and
        //     restoration assigns the CURRENT merged Asset ID while history keeps `source_asset`!
        let (fid_m1, _, aid_m1, _) =
            seed_file(&db, "hot_1", &hot_root, "2026/m1.jpg", b"merge-src-file", Some("EOS R5"));
        let (_, _, aid_target, _) =
            seed_file(&db, "hot_1", &hot_root, "2026/m2.jpg", b"merge-target-file", Some("EOS R5"));
        let ev_m1 = db
            .put_to_retention(&PutToRetentionRequest {
                op_group_id: "put-m1",
                host_id: "pc-1",
                file_id: fid_m1,
                kind: RetentionKind::Trash,
                held_rel_path: ".trash/2026/m1.jpg",
                reason: "test merge",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap()
            .event_id
            .unwrap();
        db.merge_assets(aid_m1, aid_target).unwrap();
        assert_eq!(
            db.get_active_retention(ev_m1).unwrap().unwrap().asset_id,
            Some(aid_target),
            "retained.asset_id must cascade to merged asset"
        );
        let res_m1 = db
            .restore_retained(&RestoreRetainedRequest {
                op_group_id: "rest-m1",
                host_id: "pc-1",
                event_id: ev_m1,
                conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap();
        let RestoreRetainedOutcome::Restored {
            restored_file_id: Some(restored_fid),
            asset_id: restored_aid,
            ..
        } = res_m1
        else {
            panic!("expected Restored, got {res_m1:?}");
        };
        assert_eq!(restored_aid, Some(aid_target));
        let db_aid: Option<i64> = db
            .conn
            .query_row("SELECT asset_id FROM files WHERE id = ?1", params![restored_fid], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(db_aid, Some(aid_target));
        let hist_m1 = db.get_retention_history(ev_m1).unwrap().unwrap();
        assert_eq!(hist_m1.source_asset, Some(aid_m1), "history snapshot stays immutable");
    }

    #[test]
    fn d9_3_entity_observation_distinguishes_unobserved_offline_wrong_volume_missing_corrupted_and_dup()
    {
        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let hot_stashed = dir.path().join("hot_stashed");
        let db = V11Database::create_in_memory().unwrap();
        db.upsert_host("pc-1", "Main PC", "windows").unwrap();
        seed_storage(
            &db,
            "pc-1",
            "hot_1",
            &hot_root,
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            "vol-hot-1",
        );

        let (fid1, _, _, _) =
            seed_file(&db, "hot_1", &hot_root, "2026/obs1.jpg", b"12345678", None);
        let (fid2, _, _, _) =
            seed_file(&db, "hot_1", &hot_root, "2026/obs2.jpg", b"abcdefgh", None);

        let ev1 = db
            .put_to_retention(&PutToRetentionRequest {
                op_group_id: "put-obs1",
                host_id: "pc-1",
                file_id: fid1,
                kind: RetentionKind::Trash,
                held_rel_path: ".trash/obs1.jpg",
                reason: "obs test",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap()
            .event_id
            .unwrap();

        // 1. Unobserved initial state
        assert_eq!(
            db.check_retained_observation_cached(ev1).unwrap(),
            RetentionEntityStatus::Unobserved
        );

        // 2. Duplicate held_path on same storage MUST be rejected!
        let err_dup = db
            .put_to_retention(&PutToRetentionRequest {
                op_group_id: "put-dup",
                host_id: "pc-1",
                file_id: fid2,
                kind: RetentionKind::Quarantine,
                held_rel_path: ".trash/obs1.jpg",
                reason: "dup held path",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap_err()
            .to_string();
        assert!(
            err_dup.contains("reserved by active retained")
                || err_dup.contains("collides with active retained")
                || err_dup.contains("already exists"),
            "got: {err_dup}"
        );

        // 3. Offline: move hot_root away -> Offline (NEVER missing!), restore & delete abort!
        fs::rename(&hot_root, &hot_stashed).unwrap();
        let rep_off = db
            .observe_retained_entity(ev1, "pc-1", IdentityRequirement::RequireVerified, true, false)
            .unwrap();
        assert!(matches!(rep_off.status, RetentionEntityStatus::Offline { .. }));
        assert_eq!(rep_off.recorded_observation, RetentionObservation::Unknown);
        assert!(matches!(
            db.restore_retained(&RestoreRetainedRequest {
                op_group_id: "rest-off",
                host_id: "pc-1",
                event_id: ev1,
                conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap(),
            RestoreRetainedOutcome::EntityUnusable {
                status: RetentionEntityStatus::Offline { .. },
                ..
            }
        ));
        assert!(matches!(
            db.permanently_delete_retained(&DeleteRetainedRequest {
                op_group_id: "del-off",
                host_id: "pc-1",
                event_id: ev1,
                allow_last_copy: true,
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap(),
            DeleteRetainedOutcome::EntityUnusable {
                status: RetentionEntityStatus::Offline { .. },
                ..
            }
        ));
        fs::rename(&hot_stashed, &hot_root).unwrap();

        // 4. Wrong volume -> WrongVolume (NEVER missing/corrupted!), restore & delete abort!
        write_marker(&hot_root, "vol-wrong-999");
        let rep_wv = db
            .observe_retained_entity(ev1, "pc-1", IdentityRequirement::RequireVerified, true, false)
            .unwrap();
        assert!(matches!(rep_wv.status, RetentionEntityStatus::WrongVolume { .. }));
        assert_eq!(rep_wv.recorded_observation, RetentionObservation::Unknown);
        assert!(matches!(
            db.restore_retained(&RestoreRetainedRequest {
                op_group_id: "rest-wv",
                host_id: "pc-1",
                event_id: ev1,
                conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap(),
            RestoreRetainedOutcome::EntityUnusable {
                status: RetentionEntityStatus::WrongVolume { .. },
                ..
            }
        ));
        write_marker(&hot_root, "vol-hot-1");

        // 5. Same-size different-hash -> ContentMismatch (`corrupted`), restore & delete abort!
        fs::write(hot_root.join(".trash/obs1.jpg"), b"87654321").unwrap();
        let rep_corrupt = db
            .observe_retained_entity(ev1, "pc-1", IdentityRequirement::RequireVerified, true, false)
            .unwrap();
        assert!(matches!(
            rep_corrupt.status,
            RetentionEntityStatus::ContentMismatch {
                expected_size: 8,
                actual_size: 8,
                ..
            }
        ));
        assert_eq!(rep_corrupt.recorded_observation, RetentionObservation::Corrupted);
        assert!(matches!(
            db.permanently_delete_retained(&DeleteRetainedRequest {
                op_group_id: "del-corrupt",
                host_id: "pc-1",
                event_id: ev1,
                allow_last_copy: true,
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap(),
            DeleteRetainedOutcome::EntityUnusable {
                status: RetentionEntityStatus::ContentMismatch { .. },
                ..
            }
        ));

        // 6. Missing on verified storage -> MissingOnVerifiedStorage (`missing`), restore & delete abort!
        fs::remove_file(hot_root.join(".trash/obs1.jpg")).unwrap();
        let rep_miss = db
            .observe_retained_entity(ev1, "pc-1", IdentityRequirement::RequireVerified, true, false)
            .unwrap();
        assert_eq!(rep_miss.status, RetentionEntityStatus::MissingOnVerifiedStorage);
        assert_eq!(rep_miss.recorded_observation, RetentionObservation::Missing);
        assert!(matches!(
            db.restore_retained(&RestoreRetainedRequest {
                op_group_id: "rest-miss",
                host_id: "pc-1",
                event_id: ev1,
                conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap(),
            RestoreRetainedOutcome::EntityUnusable {
                status: RetentionEntityStatus::MissingOnVerifiedStorage,
                ..
            }
        ));
    }

    #[test]
    fn d9_4_restore_conflicts_require_explicit_choice_cancel_alternate_and_post_choice_race() {
        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let db = V11Database::create_in_memory().unwrap();
        db.upsert_host("pc-1", "Main PC", "windows").unwrap();
        let sk_hot = seed_storage(
            &db,
            "pc-1",
            "hot_1",
            &hot_root,
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            "vol-hot-1",
        );

        let payload = b"conflict-test-payload";
        let (fid, _, _, _) =
            seed_file(&db, "hot_1", &hot_root, "2026/Conf.jpg", payload, None);
        let ev = db
            .put_to_retention(&PutToRetentionRequest {
                op_group_id: "put-conf",
                host_id: "pc-1",
                file_id: fid,
                kind: RetentionKind::Trash,
                held_rel_path: ".trash/Conf.jpg",
                reason: "test",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap()
            .event_id
            .unwrap();
        let orig_dst = hot_root.join("2026/Conf.jpg");
        let held_full = hot_root.join(".trash/Conf.jpg");

        // 1. Same content distinct file -> Conflict (never auto-overwrite!)
        fs::write(&orig_dst, payload).unwrap();
        let c1 = db
            .restore_retained(&RestoreRetainedRequest {
                op_group_id: "c1",
                host_id: "pc-1",
                event_id: ev,
                conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap();
        assert!(matches!(
            c1,
            RestoreRetainedOutcome::Conflict { ref reasons, .. }
                if reasons.contains(&RestoreConflictReason::DiskSameContentDistinctFile)
        ));

        // 2. Differing content -> Conflict (both preserved!)
        fs::write(&orig_dst, b"other-bytes-999").unwrap();
        let c2 = db
            .restore_retained(&RestoreRetainedRequest {
                op_group_id: "c2",
                host_id: "pc-1",
                event_id: ev,
                conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap();
        assert!(matches!(
            c2,
            RestoreRetainedOutcome::Conflict { ref reasons, .. }
                if reasons.iter().any(|r| matches!(r, RestoreConflictReason::DiskDifferingContent { .. }))
        ));
        assert_eq!(fs::read(&orig_dst).unwrap(), b"other-bytes-999");

        // 3. Hard link to held entity -> SamePhysicalFileAsHeld
        fs::remove_file(&orig_dst).unwrap();
        fs::hard_link(&held_full, &orig_dst).unwrap();
        let c3 = db
            .restore_retained(&RestoreRetainedRequest {
                op_group_id: "c3",
                host_id: "pc-1",
                event_id: ev,
                conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap();
        assert!(matches!(
            c3,
            RestoreRetainedOutcome::Conflict { ref reasons, .. }
                if reasons.contains(&RestoreConflictReason::SamePhysicalFileAsHeld)
        ));
        fs::remove_file(&orig_dst).unwrap();

        // 4. Case-insensitive collision in catalog (alternate target `2026/conf.jpg` vs `2026/Conf.jpg`)
        let c4 = db
            .restore_retained(&RestoreRetainedRequest {
                op_group_id: "c4",
                host_id: "pc-1",
                event_id: ev,
                conflict_choice: RestoreConflictChoice::RestoreToAlternate {
                    dst_storage_id: "hot_1".into(),
                    dst_rel_path: "2026/conf.jpg".into(),
                },
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap();
        assert!(matches!(
            c4,
            RestoreRetainedOutcome::Conflict { ref reasons, .. }
                if reasons.iter().any(|r| matches!(r, RestoreConflictReason::CaseInsensitivePathCollision { .. }))
        ));

        // 5. DB row only (no file on disk, different content_id at alternate path)
        db.conn
            .execute(
                "INSERT INTO contents (hash_algo, hash_hex, byte_size, media_kind, format, created_at)
                 VALUES ('blake3', 'db_only_other_hash', 5, 'image', 'jpg', 1000)",
                [],
            )
            .unwrap();
        let other_cid = db.conn.last_insert_rowid();
        db.conn
            .execute(
                "INSERT INTO files (
                    storage_key, rel_path, file_name, file_stem, ext,
                    byte_size, mtime_ns, content_id, role, presence, created_at, updated_at
                 ) VALUES (?1, '2026/dbonly.jpg', 'dbonly.jpg', 'dbonly', '.jpg', 5, 1000, ?2, 'original', 'missing', 1000, 1000)",
                params![sk_hot, other_cid],
            )
            .unwrap();
        let c5 = db
            .restore_retained(&RestoreRetainedRequest {
                op_group_id: "c5",
                host_id: "pc-1",
                event_id: ev,
                conflict_choice: RestoreConflictChoice::RestoreToAlternate {
                    dst_storage_id: "hot_1".into(),
                    dst_rel_path: "2026/dbonly.jpg".into(),
                },
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap();
        assert!(matches!(
            c5,
            RestoreRetainedOutcome::Conflict { ref reasons, .. }
                if reasons.iter().any(|r| matches!(r, RestoreConflictReason::CatalogRowOnly { .. }))
        ));

        // 6. Explicit Cancel -> Cancelled, both sides untouched
        assert_eq!(
            db.restore_retained(&RestoreRetainedRequest {
                op_group_id: "cancel",
                host_id: "pc-1",
                event_id: ev,
                conflict_choice: RestoreConflictChoice::Cancel,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap(),
            RestoreRetainedOutcome::Cancelled { event_id: ev }
        );

        // 7. Post-choice race: another process creates the chosen alternate destination right before publish!
        let race_hook = |_tmp: &Path, dst_path: &Path| {
            fs::write(dst_path, b"raced-competitor-file").unwrap();
        };
        assert!(db
            .restore_retained_inner(
                &RestoreRetainedRequest {
                    op_group_id: "race-alt",
                    host_id: "pc-1",
                    event_id: ev,
                    conflict_choice: RestoreConflictChoice::RestoreToAlternate {
                        dst_storage_id: "hot_1".into(),
                        dst_rel_path: "2026/Conf_alt.jpg".into(),
                    },
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &RetentionTestHooks {
                    after_verify_before_publish: Some(&race_hook),
                    ..Default::default()
                },
            )
            .is_err());
        // Both competitor and held entity MUST be preserved, event still active!
        assert_eq!(fs::read(hot_root.join("2026/Conf_alt.jpg")).unwrap(), b"raced-competitor-file");
        assert_eq!(fs::read(&held_full).unwrap(), payload);
        assert!(db.get_active_retention(ev).unwrap().is_some());

        // 8. Clean alternate path succeeds!
        let ok_alt = db
            .restore_retained(&RestoreRetainedRequest {
                op_group_id: "ok-alt",
                host_id: "pc-1",
                event_id: ev,
                conflict_choice: RestoreConflictChoice::RestoreToAlternate {
                    dst_storage_id: "hot_1".into(),
                    dst_rel_path: "2026/Conf_restored.jpg".into(),
                },
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap();
        assert!(matches!(ok_alt, RestoreRetainedOutcome::Restored { dry_run: false, .. }));
        assert_eq!(fs::read(hot_root.join("2026/Conf_restored.jpg")).unwrap(), payload);
        assert_eq!(fs::read(hot_root.join("2026/Conf_alt.jpg")).unwrap(), b"raced-competitor-file");
        assert!(!held_full.exists());
    }

    #[test]
    fn d9_5_operation_boundaries_reject_outside_root_junction_and_mid_op_mount_perm_content_changes()
    {
        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let hot_moved = dir.path().join("hot_moved");
        let outside_dir = dir.path().join("outside");
        fs::create_dir_all(&outside_dir).unwrap();
        let outside_file = dir.path().join("outside.jpg");
        fs::write(&outside_file, b"outside-do-not-touch").unwrap();

        let db = V11Database::create_in_memory().unwrap();
        db.upsert_host("pc-1", "Main PC", "windows").unwrap();
        seed_storage(
            &db,
            "pc-1",
            "hot_1",
            &hot_root,
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            "vol-hot-1",
        );

        let payload = b"boundary-test-payload";
        let (fid, _, _, _) =
            seed_file(&db, "hot_1", &hot_root, "2026/b.jpg", payload, None);
        let ev = db
            .put_to_retention(&PutToRetentionRequest {
                op_group_id: "put-b",
                host_id: "pc-1",
                file_id: fid,
                kind: RetentionKind::Quarantine,
                held_rel_path: ".quarantine/b.jpg",
                reason: "boundary",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap()
            .event_id
            .unwrap();

        // (a) Outside-root `../outside.jpg` rejected in RestoreToAlternate.
        assert!(db
            .restore_retained(&RestoreRetainedRequest {
                op_group_id: "rest-esc",
                host_id: "pc-1",
                event_id: ev,
                conflict_choice: RestoreConflictChoice::RestoreToAlternate {
                    dst_storage_id: "hot_1".into(),
                    dst_rel_path: "../outside.jpg".into(),
                },
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .is_err());
        assert_eq!(fs::read(&outside_file).unwrap(), b"outside-do-not-touch");

        // (b) NTFS junction / Unix symlink inside root rejected before mkdir/write!
        let junc = hot_root.join("escape_link");
        #[cfg(windows)]
        {
            let st = std::process::Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    junc.to_str().unwrap(),
                    outside_dir.to_str().unwrap(),
                ])
                .status()
                .unwrap();
            assert!(st.success());
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside_dir, &junc).unwrap();
        }
        assert!(db
            .restore_retained(&RestoreRetainedRequest {
                op_group_id: "rest-junc",
                host_id: "pc-1",
                event_id: ev,
                conflict_choice: RestoreConflictChoice::RestoreToAlternate {
                    dst_storage_id: "hot_1".into(),
                    dst_rel_path: "escape_link/sub/b.jpg".into(),
                },
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .is_err());
        assert!(!outside_dir.join("sub").exists());

        // (c) Mid-op mount root change in after_planned -> aborts without touching old root!
        let hot_root_c = hot_root.clone();
        let hot_moved_c = hot_moved.clone();
        let mount_change_hook = |_h: &Path, _d: &Path| {
            fs::rename(&hot_root_c, &hot_moved_c).unwrap();
            db.upsert_storage_mount("hot_1", "pc-1", &hot_moved_c).unwrap();
        };
        assert!(db
            .restore_retained_inner(
                &RestoreRetainedRequest {
                    op_group_id: "rest-mount-chg",
                    host_id: "pc-1",
                    event_id: ev,
                    conflict_choice: RestoreConflictChoice::RestoreToAlternate {
                        dst_storage_id: "hot_1".into(),
                        dst_rel_path: "2027/newdir/b.jpg".into(),
                    },
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &RetentionTestHooks {
                    after_planned: Some(&mount_change_hook),
                    ..Default::default()
                },
            )
            .is_err());
        assert!(!hot_root.exists(), "old mount root MUST NOT be touched");
        fs::rename(&hot_moved, &hot_root).unwrap();
        db.upsert_storage_mount("hot_1", "pc-1", &hot_root).unwrap();

        // (d) Write permission changed to read_only right before removing held file -> aborts & preserves held!
        let set_readonly_hook = |_h: &Path, _d: &Path| {
            db.conn
                .execute(
                    "UPDATE storage_config SET access_mode = 'read_only' WHERE id = 'hot_1'",
                    [],
                )
                .unwrap();
        };
        assert!(db
            .restore_retained_inner(
                &RestoreRetainedRequest {
                    op_group_id: "rest-ro-chg",
                    host_id: "pc-1",
                    event_id: ev,
                    conflict_choice: RestoreConflictChoice::RestoreToAlternate {
                        dst_storage_id: "hot_1".into(),
                        dst_rel_path: "2026/b_ro.jpg".into(),
                    },
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &RetentionTestHooks {
                    after_verified_before_remove_src: Some(&set_readonly_hook),
                    ..Default::default()
                },
            )
            .is_err());
        assert_eq!(fs::read(hot_root.join(".quarantine/b.jpg")).unwrap(), payload);
        assert!(db.get_active_retention(ev).unwrap().is_some());

        // Restore write permission and test content tampering right before removing held file.
        db.conn
            .execute(
                "UPDATE storage_config SET access_mode = 'managed' WHERE id = 'hot_1'",
                [],
            )
            .unwrap();
        let tamper_dst_hook = |_h: &Path, d_root: &Path| {
            fs::write(d_root.join("2026/b_tamper.jpg"), b"tampered-dst").unwrap();
        };
        assert!(db
            .restore_retained_inner(
                &RestoreRetainedRequest {
                    op_group_id: "rest-tamper",
                    host_id: "pc-1",
                    event_id: ev,
                    conflict_choice: RestoreConflictChoice::RestoreToAlternate {
                        dst_storage_id: "hot_1".into(),
                        dst_rel_path: "2026/b_tamper.jpg".into(),
                    },
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &RetentionTestHooks {
                    after_verified_before_remove_src: Some(&tamper_dst_hook),
                    ..Default::default()
                },
            )
            .is_err());
        assert_eq!(fs::read(hot_root.join(".quarantine/b.jpg")).unwrap(), payload);
        assert!(db.get_active_retention(ev).unwrap().is_some());
    }

    #[test]
    fn d9_6_interruptions_preserve_last_copy_and_success_recomputes_asset_chosen_and_stats() {
        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let db = V11Database::create_in_memory().unwrap();
        db.upsert_host("pc-1", "Main PC", "windows").unwrap();
        seed_storage(
            &db,
            "pc-1",
            "hot_1",
            &hot_root,
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            "vol-hot-1",
        );

        let payload = b"last-copy-precious-photo";
        let (fid, cid, aid, _) =
            seed_file(&db, "hot_1", &hot_root, "2026/last.jpg", payload, Some("EOS R6"));
        let ev = db
            .put_to_retention(&PutToRetentionRequest {
                op_group_id: "put-last",
                host_id: "pc-1",
                file_id: fid,
                kind: RetentionKind::Trash,
                held_rel_path: ".trash/last.jpg",
                reason: "test",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap()
            .event_id
            .unwrap();

        // Last-copy guard: allow_last_copy=false MUST refuse permanent delete!
        assert!(db
            .permanently_delete_retained(&DeleteRetainedRequest {
                op_group_id: "del-last-guard",
                host_id: "pc-1",
                event_id: ev,
                allow_last_copy: false,
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .is_err());
        assert_eq!(fs::read(hot_root.join(".trash/last.jpg")).unwrap(), payload);

        // 1. Interrupt during copy (forced None OS identity): no panic, held preserved, failed/pending 0.
        assert!(db
            .restore_retained_inner(
                &RestoreRetainedRequest {
                    op_group_id: "int-copy",
                    host_id: "pc-1",
                    event_id: ev,
                    conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &RetentionTestHooks {
                    force_tmp_identity_none: true,
                    ..Default::default()
                },
            )
            .is_err());
        assert_eq!(fs::read(hot_root.join(".trash/last.jpg")).unwrap(), payload);
        assert!(db.get_retention_history(ev).unwrap().unwrap().outcome.is_none());
        assert_eq!(db.count_pending_journal().unwrap(), 0);

        // 2. Interrupt after publish before verified (corrupt published dst): held preserved, not restored!
        let corrupt_pub = |_held: &Path, dst: &Path| {
            fs::write(dst, b"corrupted-after-publish").unwrap();
        };
        assert!(db
            .restore_retained_inner(
                &RestoreRetainedRequest {
                    op_group_id: "int-pub",
                    host_id: "pc-1",
                    event_id: ev,
                    conflict_choice: RestoreConflictChoice::RestoreToAlternate {
                        dst_storage_id: "hot_1".into(),
                        dst_rel_path: "2026/last_pubfail.jpg".into(),
                    },
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &RetentionTestHooks {
                    after_publish_before_verified: Some(&corrupt_pub),
                    ..Default::default()
                },
            )
            .is_err());
        assert_eq!(fs::read(hot_root.join(".trash/last.jpg")).unwrap(), payload);
        assert!(db.get_retention_history(ev).unwrap().unwrap().outcome.is_none());
        assert_eq!(db.count_pending_journal().unwrap(), 0);

        // 3. Interrupt right before removing held (concurrently fail journal): held preserved!
        let fail_j = |_h: &Path, _d: &Path| {
            let pids = db.verify_journal_pending_consistency().unwrap().pending_ids;
            db.update_journal_state(pids[0], JournalState::Failed, None, Some("conc fail"))
                .unwrap();
        };
        assert!(db
            .restore_retained_inner(
                &RestoreRetainedRequest {
                    op_group_id: "int-pre-rm",
                    host_id: "pc-1",
                    event_id: ev,
                    conflict_choice: RestoreConflictChoice::RestoreToAlternate {
                        dst_storage_id: "hot_1".into(),
                        dst_rel_path: "2026/last_prerm.jpg".into(),
                    },
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &RetentionTestHooks {
                    after_verified_before_remove_src: Some(&fail_j),
                    ..Default::default()
                },
            )
            .is_err());
        assert_eq!(fs::read(hot_root.join(".trash/last.jpg")).unwrap(), payload);
        assert!(db.get_retention_history(ev).unwrap().unwrap().outcome.is_none());
        assert_eq!(db.count_pending_journal().unwrap(), 0);

        // 4. Interrupt AFTER removing held, BEFORE DB commit -> dst file intact, NOT marked restored,
        //    `retained` still present, journal stays `verified` + `journal_pending` = 1 for #72 D10b!
        let trig_fired = Cell::new(false);
        let inject_db_fail = |_h: &Path, _d: &Path| {
            if !trig_fired.get() {
                trig_fired.set(true);
                db.conn
                    .execute_batch(
                        "CREATE TRIGGER fail_ret_close BEFORE UPDATE ON retention_history
                         WHEN NEW.outcome = 'restored' BEGIN
                             SELECT RAISE(ABORT, 'injected db commit failure');
                         END;",
                    )
                    .unwrap();
            }
        };
        assert!(db
            .restore_retained_inner(
                &RestoreRetainedRequest {
                    op_group_id: "int-post-rm",
                    host_id: "pc-1",
                    event_id: ev,
                    conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &RetentionTestHooks {
                    after_remove_src_before_db_commit: Some(&inject_db_fail),
                    ..Default::default()
                },
            )
            .is_err());
        db.conn
            .execute_batch("DROP TRIGGER IF EXISTS fail_ret_close;")
            .unwrap();
        // Restored destination has the verified copy (last copy NEVER lost!), history NOT closed,
        // `retained` row remains, and journal is `verified` with 1 live `journal_pending` row for #72!
        assert_eq!(fs::read(hot_root.join("2026/last.jpg")).unwrap(), payload);
        assert!(db.get_retention_history(ev).unwrap().unwrap().outcome.is_none());
        assert!(db.get_active_retention(ev).unwrap().is_some());
        assert_eq!(db.count_pending_journal().unwrap(), 1);
        let cons = db.verify_journal_pending_consistency().unwrap();
        assert!(cons.is_consistent());
        let pending_j = db.get_journal_entry(cons.pending_ids[0]).unwrap().unwrap();
        assert_eq!(pending_j.state, "verified");

        // 5. Clean success on a fresh file: verify asset membership, `chosen`, and catalog_generation!
        let (fid_ok, cid_ok, aid_ok, _) =
            seed_file(&db, "hot_1", &hot_root, "2026/clean.jpg", b"clean-restore-ok", Some("EOS R5"));
        let ev_ok = db
            .put_to_retention(&PutToRetentionRequest {
                op_group_id: "put-clean",
                host_id: "pc-1",
                file_id: fid_ok,
                kind: RetentionKind::Trash,
                held_rel_path: ".trash/clean.jpg",
                reason: "clean",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap()
            .event_id
            .unwrap();
        let gen_before = db.catalog_generation().unwrap();
        let ok = db
            .restore_retained(&RestoreRetainedRequest {
                op_group_id: "rest-clean",
                host_id: "pc-1",
                event_id: ev_ok,
                conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap();
        assert!(matches!(
            ok,
            RestoreRetainedOutcome::Restored {
                restored_file_id: Some(f),
                asset_id: Some(a),
                ..
            } if f == fid_ok && a == aid_ok
        ));
        assert!(db.catalog_generation().unwrap() > gen_before);
        let chosen_cid: Option<i64> = db
            .conn
            .query_row(
                "SELECT content_id FROM chosen WHERE asset_id = ?1",
                params![aid_ok],
                |r| r.get(0),
            )
            .optional()
            .unwrap();
        assert_eq!(chosen_cid, Some(cid_ok));
        let _ = (cid, aid);
    }

    #[test]
    fn review_p0_1_delete_requires_live_independent_healthy_copy_in_dry_run_and_real() {
        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let warm_root = dir.path().join("warm");
        let warm_stashed = dir.path().join("warm_stashed");
        let db = V11Database::create_in_memory().unwrap();
        db.upsert_host("pc-1", "Main PC", "windows").unwrap();
        seed_storage(
            &db,
            "pc-1",
            "hot_1",
            &hot_root,
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            "vol-hot-1",
        );
        seed_storage(
            &db,
            "pc-1",
            "warm_1",
            &warm_root,
            StorageTier::Warm,
            AccessMode::Managed,
            BackupMode::None,
            "vol-warm-1",
        );

        let payload = b"12345678";
        let (fid_a, _, _, _) =
            seed_file(&db, "hot_1", &hot_root, "2026/a.jpg", payload, None);
        let (_, _, _, _) =
            seed_file(&db, "warm_1", &warm_root, "2026/b.jpg", payload, None);

        let ev_a = db
            .put_to_retention(&PutToRetentionRequest {
                op_group_id: "put-a",
                host_id: "pc-1",
                file_id: fid_a,
                kind: RetentionKind::Trash,
                held_rel_path: ".trash/a.jpg",
                reason: "test",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap()
            .event_id
            .unwrap();

        // (a) B is missing on disk while DB row stays `present` -> MUST refuse in both dry_run & real!
        fs::remove_file(warm_root.join("2026/b.jpg")).unwrap();
        for dry in [true, false] {
            assert!(db
                .permanently_delete_retained(&DeleteRetainedRequest {
                    op_group_id: "del-b-missing",
                    host_id: "pc-1",
                    event_id: ev_a,
                    allow_last_copy: false,
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: dry,
                })
                .is_err());
        }
        assert_eq!(fs::read(hot_root.join(".trash/a.jpg")).unwrap(), payload);

        // (b) B has same size but different content -> MUST refuse in both dry_run & real!
        fs::write(warm_root.join("2026/b.jpg"), b"87654321").unwrap();
        for dry in [true, false] {
            assert!(db
                .permanently_delete_retained(&DeleteRetainedRequest {
                    op_group_id: "del-b-corrupt",
                    host_id: "pc-1",
                    event_id: ev_a,
                    allow_last_copy: false,
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: dry,
                })
                .is_err());
        }
        assert_eq!(fs::read(hot_root.join(".trash/a.jpg")).unwrap(), payload);

        // (c) Hard link to held entity A registered as a normal file -> NOT an independent copy!
        fs::remove_file(warm_root.join("2026/b.jpg")).unwrap();
        let hl_path = hot_root.join("2026/a_hardlink.jpg");
        fs::hard_link(hot_root.join(".trash/a.jpg"), &hl_path).unwrap();
        let (hl_sz, hl_hash) = hash_file_with_algo(&hl_path, HashAlgorithm::Blake3).unwrap();
        let run_hl = db.start_scan_run("hot_1", "incremental").unwrap();
        db.upsert_scanned_batch(
            &[UpsertFileInput {
                storage_id: "hot_1".into(),
                rel_path: "2026/a_hardlink.jpg".into(),
                file_name: "a_hardlink.jpg".into(),
                file_stem: "a_hardlink".into(),
                ext: ".jpg".into(),
                byte_size: hl_sz,
                mtime_ns: 1_700_000_000_000_000_000,
                ctime_ns: None,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: hl_hash,
                partial_hash: None,
                media_kind: MediaKind::Image,
                format: "jpg".into(),
                role: FileRole::Original,
                metadata: None,
            }],
            run_hl,
        )
        .unwrap();
        for dry in [true, false] {
            assert!(db
                .permanently_delete_retained(&DeleteRetainedRequest {
                    op_group_id: "del-self-alias",
                    host_id: "pc-1",
                    event_id: ev_a,
                    allow_last_copy: false,
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: dry,
                })
                .is_err());
        }
        assert_eq!(fs::read(hot_root.join(".trash/a.jpg")).unwrap(), payload);
        fs::remove_file(&hl_path).unwrap();

        // (d) B is healthy on warm_1, but warm_1 is offline -> MUST refuse (Fail Closed)!
        fs::write(warm_root.join("2026/b.jpg"), payload).unwrap();
        fs::rename(&warm_root, &warm_stashed).unwrap();
        for dry in [true, false] {
            assert!(db
                .permanently_delete_retained(&DeleteRetainedRequest {
                    op_group_id: "del-warm-offline",
                    host_id: "pc-1",
                    event_id: ev_a,
                    allow_last_copy: false,
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: dry,
                })
                .is_err());
        }
        fs::rename(&warm_stashed, &warm_root).unwrap();

        // (e) B is online, verified, independent, and hash-matched -> dry_run & real succeed!
        let dry_ok = db
            .permanently_delete_retained(&DeleteRetainedRequest {
                op_group_id: "del-ok-dry",
                host_id: "pc-1",
                event_id: ev_a,
                allow_last_copy: false,
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: true,
            })
            .unwrap();
        assert!(matches!(dry_ok, DeleteRetainedOutcome::Deleted { dry_run: true, .. }));
        assert!(hot_root.join(".trash/a.jpg").exists());

        let real_ok = db
            .permanently_delete_retained(&DeleteRetainedRequest {
                op_group_id: "del-ok-real",
                host_id: "pc-1",
                event_id: ev_a,
                allow_last_copy: false,
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap();
        assert!(matches!(real_ok, DeleteRetainedOutcome::Deleted { dry_run: false, .. }));
        assert!(!hot_root.join(".trash/a.jpg").exists());
        assert_eq!(fs::read(warm_root.join("2026/b.jpg")).unwrap(), payload);
    }

    #[test]
    fn review_p0_2_quarantine_to_trash_aborts_if_source_tampered_before_removal() {
        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let db = V11Database::create_in_memory().unwrap();
        db.upsert_host("pc-1", "Main PC", "windows").unwrap();
        seed_storage(
            &db,
            "pc-1",
            "hot_1",
            &hot_root,
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            "vol-hot-1",
        );

        let (fid, _, _, _) =
            seed_file(&db, "hot_1", &hot_root, "2026/qsrc.jpg", b"original", None);
        let q_ev = db
            .put_to_retention(&PutToRetentionRequest {
                op_group_id: "put-qsrc",
                host_id: "pc-1",
                file_id: fid,
                kind: RetentionKind::Quarantine,
                held_rel_path: ".quarantine/qsrc.jpg",
                reason: "dup",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap()
            .event_id
            .unwrap();

        // Replace 8-byte "original" with same-length "modified" right before removing quarantine source!
        let tamper_old_q = |old_held: &Path, _new_held: &Path| {
            fs::write(old_held, b"modified").unwrap();
        };
        let err = db
            .move_quarantine_to_trash_inner(
                &QuarantineToTrashRequest {
                    op_group_id: "q2t-tamper",
                    host_id: "pc-1",
                    quarantine_event_id: q_ev,
                    new_trash_held_rel_path: ".trash/qsrc.jpg",
                    reason: "move to trash",
                    expires_ns: None,
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: false,
                },
                &RetentionTestHooks {
                    after_verified_before_remove_src: Some(&tamper_old_q),
                    ..Default::default()
                },
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("changed externally"), "got: {err}");

        // Modified quarantine file MUST be preserved, quarantine NOT closed, no trash allocated, 0 committed!
        assert_eq!(fs::read(hot_root.join(".quarantine/qsrc.jpg")).unwrap(), b"modified");
        assert!(db.get_retention_history(q_ev).unwrap().unwrap().outcome.is_none());
        assert!(db.get_active_retention(q_ev).unwrap().is_some());
        assert!(db.list_active_retentions(Some(RetentionKind::Trash)).unwrap().is_empty());
        let committed: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM journal_history WHERE op_group_id = 'q2t-tamper' AND state = 'committed'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(committed, 0);
    }

    #[test]
    fn review_p1_3_files_and_retained_never_double_allocate_same_path() {
        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let db = V11Database::create_in_memory().unwrap();
        db.upsert_host("pc-1", "Main PC", "windows").unwrap();
        seed_storage(
            &db,
            "pc-1",
            "hot_1",
            &hot_root,
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            "vol-hot-1",
        );

        let payload = b"shared-payload-ab";
        let (fid_a, _, _, _) =
            seed_file(&db, "hot_1", &hot_root, "2026/a.jpg", payload, None);
        let (fid_b, _, _, _) =
            seed_file(&db, "hot_1", &hot_root, "2026/b.jpg", payload, None);
        let (fid_c, _, _, _) =
            seed_file(&db, "hot_1", &hot_root, "2026/c.jpg", b"other-c", None);

        let ev_a = db
            .put_to_retention(&PutToRetentionRequest {
                op_group_id: "put-a",
                host_id: "pc-1",
                file_id: fid_a,
                kind: RetentionKind::Trash,
                held_rel_path: ".trash/a.jpg",
                reason: "a",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap()
            .event_id
            .unwrap();
        let ev_b = db
            .put_to_retention(&PutToRetentionRequest {
                op_group_id: "put-b",
                host_id: "pc-1",
                file_id: fid_b,
                kind: RetentionKind::Trash,
                held_rel_path: ".trash/b.jpg",
                reason: "b",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap()
            .event_id
            .unwrap();

        // Delete physical held file of B only, then try to restore A into B's reserved held_path!
        fs::remove_file(hot_root.join(".trash/b.jpg")).unwrap();
        let conf = db
            .restore_retained(&RestoreRetainedRequest {
                op_group_id: "rest-a-into-b",
                host_id: "pc-1",
                event_id: ev_a,
                conflict_choice: RestoreConflictChoice::RestoreToAlternate {
                    dst_storage_id: "hot_1".into(),
                    dst_rel_path: ".trash/b.jpg".into(),
                },
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap();
        assert!(matches!(
            conf,
            RestoreRetainedOutcome::Conflict { ref reasons, .. }
                if reasons.iter().any(|r| matches!(r, RestoreConflictReason::RetainedPathReserved { event_id, .. } if *event_id == ev_b))
        ));

        // Conversely, try to put C into `2026/a.jpg` where only a missing `files` placeholder exists -> MUST refuse!
        let err_put = db
            .put_to_retention(&PutToRetentionRequest {
                op_group_id: "put-c-into-files-row",
                host_id: "pc-1",
                file_id: fid_c,
                kind: RetentionKind::Trash,
                held_rel_path: "2026/a.jpg",
                reason: "collide with files row",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap_err()
            .to_string();
        assert!(err_put.contains("collides with catalog file"), "got: {err_put}");
    }

    #[test]
    fn review_p1_4_quarantine_to_trash_then_restore_to_original_location_works_and_protects_reused_rows()
    {
        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let db = V11Database::create_in_memory().unwrap();
        db.upsert_host("pc-1", "Main PC", "windows").unwrap();
        seed_storage(
            &db,
            "pc-1",
            "hot_1",
            &hot_root,
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            "vol-hot-1",
        );

        // (a) Normal roundtrip: Quarantine -> Trash -> RequireExplicitChoice restore to original location!
        let (fid1, _, _, _) =
            seed_file(&db, "hot_1", &hot_root, "2026/rt.jpg", b"roundtrip-payload", None);
        let q1 = db
            .put_to_retention(&PutToRetentionRequest {
                op_group_id: "rt-q",
                host_id: "pc-1",
                file_id: fid1,
                kind: RetentionKind::Quarantine,
                held_rel_path: ".quarantine/rt.jpg",
                reason: "dup",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap()
            .event_id
            .unwrap();
        let t1 = db
            .move_quarantine_to_trash(&QuarantineToTrashRequest {
                op_group_id: "rt-q2t",
                host_id: "pc-1",
                quarantine_event_id: q1,
                new_trash_held_rel_path: ".trash/rt.jpg",
                reason: "to trash",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap()
            .new_trash_event_id
            .unwrap();
        let role_mid: String = db
            .conn
            .query_row("SELECT role FROM files WHERE id = ?1", params![fid1], |r| r.get(0))
            .unwrap();
        assert_eq!(role_mid, "trashed");

        let restored = db
            .restore_retained(&RestoreRetainedRequest {
                op_group_id: "rt-rest",
                host_id: "pc-1",
                event_id: t1,
                conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap();
        assert!(matches!(
            restored,
            RestoreRetainedOutcome::Restored {
                restored_file_id: Some(f),
                ref restore_role,
                ..
            } if f == fid1 && restore_role == "original"
        ));
        let (final_role, final_pres): (String, String) = db
            .conn
            .query_row(
                "SELECT role, presence FROM files WHERE id = ?1",
                params![fid1],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(final_role, "original");
        assert_eq!(final_pres, "present");

        // (b) Reused original path: Quarantine -> new live file at original path -> Quarantine -> Trash
        //     MUST NOT modify the new live file's role!
        let (fid2, _, _, _) =
            seed_file(&db, "hot_1", &hot_root, "2026/reused2.jpg", b"old-2", None);
        let q2 = db
            .put_to_retention(&PutToRetentionRequest {
                op_group_id: "ru-q",
                host_id: "pc-1",
                file_id: fid2,
                kind: RetentionKind::Quarantine,
                held_rel_path: ".quarantine/reused2.jpg",
                reason: "dup",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap()
            .event_id
            .unwrap();
        let (live_fid2, _, _, _) =
            seed_file(&db, "hot_1", &hot_root, "2026/reused2.jpg", b"brand-new-2", None);
        db.move_quarantine_to_trash(&QuarantineToTrashRequest {
            op_group_id: "ru-q2t",
            host_id: "pc-1",
            quarantine_event_id: q2,
            new_trash_held_rel_path: ".trash/reused2.jpg",
            reason: "to trash",
            expires_ns: None,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap();
        let (live_role, live_pres): (String, String) = db
            .conn
            .query_row(
                "SELECT role, presence FROM files WHERE id = ?1",
                params![live_fid2],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(live_role, "original");
        assert_eq!(live_pres, "present");
    }

    #[test]
    fn review_p1_5_delete_verified_failure_marks_failed_and_pending_blocks_redelete() {
        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let warm_root = dir.path().join("warm");
        let db = V11Database::create_in_memory().unwrap();
        db.upsert_host("pc-1", "Main PC", "windows").unwrap();
        seed_storage(
            &db,
            "pc-1",
            "hot_1",
            &hot_root,
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            "vol-hot-1",
        );
        seed_storage(
            &db,
            "pc-1",
            "warm_1",
            &warm_root,
            StorageTier::Warm,
            AccessMode::Managed,
            BackupMode::None,
            "vol-warm-1",
        );

        let payload = b"delete-verified-fail-test";
        let (fid_a, _, _, _) =
            seed_file(&db, "hot_1", &hot_root, "2026/dvf.jpg", payload, None);
        let (_, _, _, _) =
            seed_file(&db, "warm_1", &warm_root, "2026/dvf.jpg", payload, None);
        let ev = db
            .put_to_retention(&PutToRetentionRequest {
                op_group_id: "put-dvf",
                host_id: "pc-1",
                file_id: fid_a,
                kind: RetentionKind::Trash,
                held_rel_path: ".trash/dvf.jpg",
                reason: "test",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap()
            .event_id
            .unwrap();

        // (a) Reject ONLY `verified` update on journal_history -> fails cleanly, transitions to `failed`, pending == 0!
        db.conn
            .execute_batch(
                "CREATE TRIGGER fail_del_verified BEFORE UPDATE ON journal_history
                 WHEN NEW.state = 'verified' BEGIN
                     SELECT RAISE(ABORT, 'injected verified failure');
                 END;",
            )
            .unwrap();
        assert!(db
            .permanently_delete_retained(&DeleteRetainedRequest {
                op_group_id: "del-ver-fail",
                host_id: "pc-1",
                event_id: ev,
                allow_last_copy: false,
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .is_err());
        db.conn
            .execute_batch("DROP TRIGGER fail_del_verified;")
            .unwrap();
        assert_eq!(fs::read(hot_root.join(".trash/dvf.jpg")).unwrap(), payload);
        assert_eq!(db.count_pending_journal().unwrap(), 0, "failed pre-removal MUST clear pending");

        // (b) If an incomplete pending operation exists for the same target, new deletion MUST be refused!
        let stray_jid = db
            .insert_journal_entry(&JournalEntryInput {
                op_group_id: "stray-pending".into(),
                op_type: JournalOpType::TrashDelete,
                state: JournalState::Planned,
                host_id: Some("pc-1".into()),
                asset_id: None,
                file_id: None,
                src_storage_id: Some("hot_1".into()),
                src_rel_path: Some(".trash/dvf.jpg".into()),
                dst_storage_id: Some("hot_1".into()),
                dst_rel_path: Some(".trash/dvf.jpg".into()),
                expected_algo: Some("blake3".into()),
                expected_hash: None,
                actual_hash: None,
                byte_size: None,
                error_message: None,
            })
            .unwrap();
        let err_pending = db
            .permanently_delete_retained(&DeleteRetainedRequest {
                op_group_id: "del-blocked-by-pending",
                host_id: "pc-1",
                event_id: ev,
                allow_last_copy: false,
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap_err()
            .to_string();
        assert!(err_pending.contains("still pending"), "got: {err_pending}");
        db.update_journal_state(stray_jid, JournalState::Failed, None, Some("cleaned"))
            .unwrap();

        // Retry now succeeds cleanly with 0 pending!
        let ok = db
            .permanently_delete_retained(&DeleteRetainedRequest {
                op_group_id: "del-retry-ok",
                host_id: "pc-1",
                event_id: ev,
                allow_last_copy: false,
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap();
        assert!(matches!(ok, DeleteRetainedOutcome::Deleted { dry_run: false, .. }));
        assert_eq!(db.count_pending_journal().unwrap(), 0);
    }

    #[test]
    fn review_p2_6_observe_retained_entity_all_four_flag_combinations() {
        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let db = V11Database::create_in_memory().unwrap();
        db.upsert_host("pc-1", "Main PC", "windows").unwrap();
        seed_storage(
            &db,
            "pc-1",
            "hot_1",
            &hot_root,
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            "vol-hot-1",
        );

        let (fid, _, _, _) =
            seed_file(&db, "hot_1", &hot_root, "2026/obs4.jpg", b"obs-4-combos", None);
        let ev = db
            .put_to_retention(&PutToRetentionRequest {
                op_group_id: "put-obs4",
                host_id: "pc-1",
                file_id: fid,
                kind: RetentionKind::Trash,
                held_rel_path: ".trash/obs4.jpg",
                reason: "obs",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap()
            .event_id
            .unwrap();

        // All 3 non-persisting combinations MUST produce ZERO SQLite total_changes!
        for (persist, dry_run) in [(false, false), (false, true), (true, true)] {
            let before = db.conn.total_changes();
            let rep = db
                .observe_retained_entity(
                    ev,
                    "pc-1",
                    IdentityRequirement::RequireVerified,
                    persist,
                    dry_run,
                )
                .unwrap();
            assert!(matches!(rep.status, RetentionEntityStatus::VerifiedPresent { .. }));
            assert_eq!(rep.recorded_observation, RetentionObservation::Unknown);
            assert_eq!(
                db.conn.total_changes(),
                before,
                "persist={persist}, dry_run={dry_run} MUST perform ZERO DB writes"
            );
        }

        // Only (persist=true, dry_run=false) writes observation = 'present'!
        let rep_persist = db
            .observe_retained_entity(ev, "pc-1", IdentityRequirement::RequireVerified, true, false)
            .unwrap();
        assert_eq!(rep_persist.recorded_observation, RetentionObservation::Present);
    }

    #[test]
    fn review_p1_7_post_removal_db_commit_failure_across_all_four_operations_for_d10b() {
        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let db = V11Database::create_in_memory().unwrap();
        db.upsert_host("pc-1", "Main PC", "windows").unwrap();
        seed_storage(
            &db,
            "pc-1",
            "hot_1",
            &hot_root,
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            "vol-hot-1",
        );

        let install_commit_block = |db: &V11Database| {
            db.conn
                .execute_batch(
                    "CREATE TRIGGER fail_committed_only BEFORE UPDATE ON journal_history
                     WHEN NEW.state = 'committed' BEGIN
                         SELECT RAISE(ABORT, 'injected committed failure');
                     END;",
                )
                .unwrap();
        };
        let drop_commit_block = |db: &V11Database| {
            db.conn
                .execute_batch("DROP TRIGGER IF EXISTS fail_committed_only;")
                .unwrap();
        };

        // 1. New retention (put_to_retention): src gone, held exists, no new history/retained,
        //    journal verified + pending=1 with `d9_recovery=` containing reason/expires_ns!
        let (fid1, _, _, _) =
            seed_file(&db, "hot_1", &hot_root, "2026/op1.jpg", b"op1-bytes", None);
        install_commit_block(&db);
        assert!(db
            .put_to_retention(&PutToRetentionRequest {
                op_group_id: "p7-put",
                host_id: "pc-1",
                file_id: fid1,
                kind: RetentionKind::Trash,
                held_rel_path: ".trash/op1.jpg",
                reason: "keep-this-reason",
                expires_ns: Some(9_999_999),
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .is_err());
        drop_commit_block(&db);
        assert!(!hot_root.join("2026/op1.jpg").exists());
        assert_eq!(fs::read(hot_root.join(".trash/op1.jpg")).unwrap(), b"op1-bytes");
        assert!(db.list_active_retentions(None).unwrap().is_empty());
        let p1 = db.verify_journal_pending_consistency().unwrap().pending_ids;
        assert_eq!(p1.len(), 1);
        let j1 = db.get_journal_entry(p1[0]).unwrap().unwrap();
        assert_eq!(j1.state, "verified");
        let msg1 = j1.error_message.as_deref().unwrap_or("");
        assert!(msg1.contains("d9_recovery=") && msg1.contains("keep-this-reason") && msg1.contains("9999999"));
        db.update_journal_state(p1[0], JournalState::Failed, None, Some("reset")).unwrap();

        // 2. Quarantine -> Trash: old quarantine gone, new trash exists, old quarantine still active, no new trash row!
        let (fid2, _, _, _) =
            seed_file(&db, "hot_1", &hot_root, "2026/op2.jpg", b"op2-bytes", None);
        let q2 = db
            .put_to_retention(&PutToRetentionRequest {
                op_group_id: "p7-q2-seed",
                host_id: "pc-1",
                file_id: fid2,
                kind: RetentionKind::Quarantine,
                held_rel_path: ".quarantine/op2.jpg",
                reason: "q2",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap()
            .event_id
            .unwrap();
        install_commit_block(&db);
        assert!(db
            .move_quarantine_to_trash(&QuarantineToTrashRequest {
                op_group_id: "p7-q2t",
                host_id: "pc-1",
                quarantine_event_id: q2,
                new_trash_held_rel_path: ".trash/op2.jpg",
                reason: "q2t-reason",
                expires_ns: Some(8_888_888),
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .is_err());
        drop_commit_block(&db);
        assert!(!hot_root.join(".quarantine/op2.jpg").exists());
        assert_eq!(fs::read(hot_root.join(".trash/op2.jpg")).unwrap(), b"op2-bytes");
        assert!(db.get_active_retention(q2).unwrap().is_some());
        assert!(db.list_active_retentions(Some(RetentionKind::Trash)).unwrap().is_empty());
        let p2 = db.verify_journal_pending_consistency().unwrap().pending_ids;
        assert_eq!(p2.len(), 1);
        let j2 = db.get_journal_entry(p2[0]).unwrap().unwrap();
        assert_eq!(j2.state, "verified");
        assert!(j2.error_message.as_deref().unwrap_or("").contains("q2t-reason"));
        db.update_journal_state(p2[0], JournalState::Failed, None, Some("reset")).unwrap();

        // 3. Permanent delete: held file gone, no copy destination, old event still active!
        let (fid3, _, _, _) =
            seed_file(&db, "hot_1", &hot_root, "2026/op3.jpg", b"op3-bytes", None);
        let t3 = db
            .put_to_retention(&PutToRetentionRequest {
                op_group_id: "p7-t3-seed",
                host_id: "pc-1",
                file_id: fid3,
                kind: RetentionKind::Trash,
                held_rel_path: ".trash/op3.jpg",
                reason: "t3",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap()
            .event_id
            .unwrap();
        install_commit_block(&db);
        assert!(db
            .permanently_delete_retained(&DeleteRetainedRequest {
                op_group_id: "p7-del",
                host_id: "pc-1",
                event_id: t3,
                allow_last_copy: true,
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .is_err());
        drop_commit_block(&db);
        assert!(!hot_root.join(".trash/op3.jpg").exists());
        assert!(db.get_active_retention(t3).unwrap().is_some());
        let p3 = db.verify_journal_pending_consistency().unwrap().pending_ids;
        assert_eq!(p3.len(), 1);
        assert_eq!(db.get_journal_entry(p3[0]).unwrap().unwrap().state, "verified");
        db.update_journal_state(p3[0], JournalState::Failed, None, Some("reset")).unwrap();

        // 4. Restore: held file gone, restored destination intact, old event still active!
        let (fid4, _, _, _) =
            seed_file(&db, "hot_1", &hot_root, "2026/op4.jpg", b"op4-bytes", None);
        let t4 = db
            .put_to_retention(&PutToRetentionRequest {
                op_group_id: "p7-t4-seed",
                host_id: "pc-1",
                file_id: fid4,
                kind: RetentionKind::Trash,
                held_rel_path: ".trash/op4.jpg",
                reason: "t4",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap()
            .event_id
            .unwrap();
        install_commit_block(&db);
        assert!(db
            .restore_retained(&RestoreRetainedRequest {
                op_group_id: "p7-rest",
                host_id: "pc-1",
                event_id: t4,
                conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .is_err());
        drop_commit_block(&db);
        assert!(!hot_root.join(".trash/op4.jpg").exists());
        assert_eq!(fs::read(hot_root.join("2026/op4.jpg")).unwrap(), b"op4-bytes");
        assert!(db.get_active_retention(t4).unwrap().is_some());
        let p4 = db.verify_journal_pending_consistency().unwrap().pending_ids;
        assert_eq!(p4.len(), 1);
        assert_eq!(db.get_journal_entry(p4[0]).unwrap().unwrap().state, "verified");
    }

    #[test]
    fn rereview_p1_scan_move_backup_ingest_reject_retained_paths_and_shadowed_held_files_protected()
    {
        use crate::v11::{V11BackupFileRequest, V11MoveFileRequest};

        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let warm_root = dir.path().join("warm");
        let bak_root = dir.path().join("bak");
        let db = V11Database::create_in_memory().unwrap();
        db.upsert_host("pc-1", "Main PC", "windows").unwrap();
        let sk_hot = seed_storage(
            &db,
            "pc-1",
            "hot_1",
            &hot_root,
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            "vol-hot-1",
        );
        seed_storage(
            &db,
            "pc-1",
            "warm_1",
            &warm_root,
            StorageTier::Warm,
            AccessMode::Managed,
            BackupMode::None,
            "vol-warm-1",
        );
        seed_storage(
            &db,
            "pc-1",
            "bak_1",
            &bak_root,
            StorageTier::Backup,
            AccessMode::Managed,
            BackupMode::Managed,
            "vol-bak-1",
        );

        let payload = b"retained-reserved-payload";
        let (fid_a, cid_a, _, hash_a) =
            seed_file(&db, "hot_1", &hot_root, "2026/a.jpg", payload, None);
        let (fid_other, _, _, _) =
            seed_file(&db, "warm_1", &warm_root, "2026/other.jpg", payload, None);

        let ev_a = db
            .put_to_retention(&PutToRetentionRequest {
                op_group_id: "put-a",
                host_id: "pc-1",
                file_id: fid_a,
                kind: RetentionKind::Quarantine,
                held_rel_path: "held/a.jpg",
                reason: "dup",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap()
            .event_id
            .unwrap();

        // 1. Scan (`upsert_scanned_batch`) MUST reject registering reserved `held/a.jpg`!
        let run_scan = db.start_scan_run("hot_1", "incremental").unwrap();
        let err_scan = db
            .upsert_scanned_batch(
                &[UpsertFileInput {
                    storage_id: "hot_1".into(),
                    rel_path: "held/a.jpg".into(),
                    file_name: "a.jpg".into(),
                    file_stem: "a".into(),
                    ext: ".jpg".into(),
                    byte_size: payload.len() as u64,
                    mtime_ns: 1_700_000_000_000_000_000,
                    ctime_ns: None,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: hash_a.clone(),
                    partial_hash: None,
                    media_kind: MediaKind::Image,
                    format: "jpg".into(),
                    role: FileRole::Original,
                    metadata: None,
                }],
                run_scan,
            )
            .unwrap_err()
            .to_string();
        assert!(err_scan.contains("reserved by active retained"), "got: {err_scan}");

        // 2. Move of same-content `other.jpg` into reserved `held/a.jpg` (physical held file present)
        //    MUST be rejected (dry_run & real), preserving `other.jpg`!
        for dry in [true, false] {
            let err_mv = db
                .move_file(&V11MoveFileRequest {
                    op_group_id: "mv-into-held-present",
                    host_id: "pc-1",
                    file_id: fid_other,
                    dst_storage_id: "hot_1",
                    dst_rel_path: "held/a.jpg",
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: dry,
                })
                .unwrap_err()
                .to_string();
            assert!(err_mv.contains("reserved by active retained"), "got: {err_mv}");
        }
        assert_eq!(fs::read(warm_root.join("2026/other.jpg")).unwrap(), payload);

        // 3. Move of same-content `other.jpg` into reserved `held/a.jpg` when physical held file is
        //    missing MUST ALSO be rejected, preserving `other.jpg`!
        let stashed_held = dir.path().join("stashed_held_a.jpg");
        fs::rename(hot_root.join("held/a.jpg"), &stashed_held).unwrap();
        let err_mv_missing = db
            .move_file(&V11MoveFileRequest {
                op_group_id: "mv-into-held-missing",
                host_id: "pc-1",
                file_id: fid_other,
                dst_storage_id: "hot_1",
                dst_rel_path: "held/a.jpg",
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap_err()
            .to_string();
        assert!(
            err_mv_missing.contains("reserved by active retained"),
            "got: {err_mv_missing}"
        );
        assert_eq!(fs::read(warm_root.join("2026/other.jpg")).unwrap(), payload);
        fs::rename(&stashed_held, hot_root.join("held/a.jpg")).unwrap();

        // 4. Backup into a path reserved by `retained` on backup storage MUST be rejected too!
        let sk_bak = resolve_storage_key(&db.conn, "bak_1").unwrap();
        db.conn
            .execute(
                "INSERT INTO retention_history (
                    kind, legacy_id, source_file, source_asset, source_content,
                    storage, original_path, original_role, held_path,
                    hash_algo, hash_hex, bytes, reason, last_copy,
                    entered, expires, restored, deleted, outcome
                 ) VALUES ('trash', 99, NULL, NULL, ?1, 'bak_1', '2026/x.jpg', 'original', 'held/bak_res.jpg',
                           'blake3', ?2, ?3, 'test', 0, 1000, NULL, NULL, NULL, NULL)",
                params![cid_a, hash_a, payload.len() as i64],
            )
            .unwrap();
        let bak_ev = db.conn.last_insert_rowid();
        db.conn
            .execute(
                "INSERT INTO retained (event_id, storage_key, held_path, asset_id, content_id, restore_role, observation)
                 VALUES (?1, ?2, 'held/bak_res.jpg', NULL, ?3, 'original', 'unknown')",
                params![bak_ev, sk_bak, cid_a],
            )
            .unwrap();
        let err_bak = db
            .backup_file(&V11BackupFileRequest {
                op_group_id: "bak-into-held",
                host_id: "pc-1",
                file_id: fid_other,
                dst_storage_id: "bak_1",
                dst_rel_path: "held/bak_res.jpg",
                dst_sealed: false,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap_err()
            .to_string();
        assert!(err_bak.contains("reserved by active retained"), "got: {err_bak}");

        // 5. If a catalog ALREADY has a double-registered live `files` row at `held/a.jpg`,
        //    restore, quarantine_to_trash, and permanent delete MUST refuse to silently delete it!
        db.conn
            .execute(
                "INSERT INTO files (
                    storage_key, rel_path, file_name, file_stem, ext,
                    byte_size, mtime_ns, content_id, role, presence, created_at, updated_at
                 ) VALUES (?1, 'held/a.jpg', 'a.jpg', 'a', '.jpg', ?2, 1000, ?3, 'original', 'present', 1000, 1000)",
                params![sk_hot, payload.len() as i64, cid_a],
            )
            .unwrap();
        let shadow_fid = db.conn.last_insert_rowid();

        assert!(db
            .restore_retained(&RestoreRetainedRequest {
                op_group_id: "rest-shadowed",
                host_id: "pc-1",
                event_id: ev_a,
                conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .is_err());
        assert!(db
            .move_quarantine_to_trash(&QuarantineToTrashRequest {
                op_group_id: "q2t-shadowed",
                host_id: "pc-1",
                quarantine_event_id: ev_a,
                new_trash_held_rel_path: ".trash/a_new.jpg",
                reason: "shadowed",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .is_err());
        assert!(db
            .permanently_delete_retained(&DeleteRetainedRequest {
                op_group_id: "del-shadowed",
                host_id: "pc-1",
                event_id: ev_a,
                allow_last_copy: true,
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .is_err());
        assert_eq!(fs::read(hot_root.join("held/a.jpg")).unwrap(), payload);

        // Remove the synthetic shadowed row; restoring ev_a succeeds cleanly with NO phantom present row at held/a.jpg!
        db.conn
            .execute("DELETE FROM files WHERE id = ?1", params![shadow_fid])
            .unwrap();
        let ok = db
            .restore_retained(&RestoreRetainedRequest {
                op_group_id: "rest-clean-after",
                host_id: "pc-1",
                event_id: ev_a,
                conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap();
        assert!(matches!(ok, RestoreRetainedOutcome::Restored { dry_run: false, .. }));
        let phantom_count: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM files WHERE storage_key = ?1 AND rel_path = 'held/a.jpg' AND presence = 'present'",
                params![sk_hot],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(phantom_count, 0, "NO phantom present row may remain at held/a.jpg");
    }

    #[test]
    fn rereview2_p1_non_ascii_case_folding_and_double_registered_source_guards() {
        use crate::v11::V11MoveFileRequest;

        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let warm_root = dir.path().join("warm");
        let db = V11Database::create_in_memory().unwrap();
        db.upsert_host("pc-1", "Main PC", "windows").unwrap();
        let sk_hot = seed_storage(
            &db,
            "pc-1",
            "hot_1",
            &hot_root,
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            "vol-hot-1",
        );
        seed_storage(
            &db,
            "pc-1",
            "warm_1",
            &warm_root,
            StorageTier::Warm,
            AccessMode::Managed,
            BackupMode::None,
            "vol-warm-1",
        );

        let payload = b"non-ascii-case-fold-payload";
        let (fid_a, cid_a, _, hash_a) =
            seed_file(&db, "hot_1", &hot_root, "2026/a.jpg", payload, None);
        let (fid_other, _, _, _) =
            seed_file(&db, "warm_1", &warm_root, "2026/other.jpg", payload, None);

        // Retain into non-ASCII uppercase `held/É.jpg`.
        let ev_a = db
            .put_to_retention(&PutToRetentionRequest {
                op_group_id: "put-nonascii",
                host_id: "pc-1",
                file_id: fid_a,
                kind: RetentionKind::Quarantine,
                held_rel_path: "held/\u{00C9}.jpg",
                reason: "non-ascii test",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap()
            .event_id
            .unwrap();

        // 1a. Scan (`upsert_scanned_batch`) with lowercase `held/é.jpg` MUST be rejected!
        let run_scan = db.start_scan_run("hot_1", "incremental").unwrap();
        let err_scan = db
            .upsert_scanned_batch(
                &[UpsertFileInput {
                    storage_id: "hot_1".into(),
                    rel_path: "held/\u{00E9}.jpg".into(),
                    file_name: "\u{00E9}.jpg".into(),
                    file_stem: "\u{00E9}".into(),
                    ext: ".jpg".into(),
                    byte_size: payload.len() as u64,
                    mtime_ns: 1_700_000_000_000_000_000,
                    ctime_ns: None,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: hash_a.clone(),
                    partial_hash: None,
                    media_kind: MediaKind::Image,
                    format: "jpg".into(),
                    role: FileRole::Original,
                    metadata: None,
                }],
                run_scan,
            )
            .unwrap_err()
            .to_string();
        assert!(err_scan.contains("reserved by active retained"), "got: {err_scan}");

        // 1b. Move same-content `other.jpg` into `held/é.jpg` (physical held file present) -> rejected!
        let err_mv1 = db
            .move_file(&V11MoveFileRequest {
                op_group_id: "mv-nonascii-present",
                host_id: "pc-1",
                file_id: fid_other,
                dst_storage_id: "hot_1",
                dst_rel_path: "held/\u{00E9}.jpg",
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap_err()
            .to_string();
        assert!(err_mv1.contains("reserved by active retained"), "got: {err_mv1}");
        assert_eq!(fs::read(warm_root.join("2026/other.jpg")).unwrap(), payload);

        // 1c. Move same-content `other.jpg` into `held/é.jpg` when physical held file is missing -> rejected!
        let stashed = dir.path().join("stashed_nonascii.jpg");
        fs::rename(hot_root.join("held/\u{00C9}.jpg"), &stashed).unwrap();
        let err_mv2 = db
            .move_file(&V11MoveFileRequest {
                op_group_id: "mv-nonascii-missing",
                host_id: "pc-1",
                file_id: fid_other,
                dst_storage_id: "hot_1",
                dst_rel_path: "held/\u{00E9}.jpg",
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap_err()
            .to_string();
        assert!(err_mv2.contains("reserved by active retained"), "got: {err_mv2}");
        assert_eq!(fs::read(warm_root.join("2026/other.jpg")).unwrap(), payload);
        fs::rename(&stashed, hot_root.join("held/\u{00C9}.jpg")).unwrap();

        // 2. Simulate pre-existing double-registered live `files` row at `held/É.jpg`:
        //    BOTH `move_file` AND `put_to_retention` using that File ID as source MUST be rejected
        //    in BOTH dry_run and real runs, preserving held entity, retention history, and source row!
        db.conn
            .execute(
                "INSERT INTO files (
                    storage_key, rel_path, file_name, file_stem, ext,
                    byte_size, mtime_ns, content_id, role, presence, created_at, updated_at
                 ) VALUES (?1, 'held/\u{00C9}.jpg', '\u{00C9}.jpg', '\u{00C9}', '.jpg', ?2, 1000, ?3, 'original', 'present', 1000, 1000)",
                params![sk_hot, payload.len() as i64, cid_a],
            )
            .unwrap();
        let dup_src_fid = db.conn.last_insert_rowid();

        for dry in [true, false] {
            let err_mv_src = db
                .move_file(&V11MoveFileRequest {
                    op_group_id: "mv-from-reserved-src",
                    host_id: "pc-1",
                    file_id: dup_src_fid,
                    dst_storage_id: "hot_1",
                    dst_rel_path: "2026/normal.jpg",
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: dry,
                })
                .unwrap_err()
                .to_string();
            assert!(
                err_mv_src.contains("reserved by active retained"),
                "got: {err_mv_src}"
            );

            let err_put_src = db
                .put_to_retention(&PutToRetentionRequest {
                    op_group_id: "put-from-reserved-src",
                    host_id: "pc-1",
                    file_id: dup_src_fid,
                    kind: RetentionKind::Trash,
                    held_rel_path: ".trash/from_dup.jpg",
                    reason: "should fail",
                    expires_ns: None,
                    min_free_bytes: 0,
                    available_bytes_override: Some(1_000_000),
                    identity_req: IdentityRequirement::RequireVerified,
                    dry_run: dry,
                })
                .unwrap_err()
                .to_string();
            assert!(
                err_put_src.contains("reserved by active retained"),
                "got: {err_put_src}"
            );
        }

        // Held file, retention event, and synthetic source row MUST all remain intact!
        assert_eq!(fs::read(hot_root.join("held/\u{00C9}.jpg")).unwrap(), payload);
        assert!(!hot_root.join("2026/normal.jpg").exists());
        assert!(db.get_active_retention(ev_a).unwrap().is_some());
        let src_pres: String = db
            .conn
            .query_row(
                "SELECT presence FROM files WHERE id = ?1",
                params![dup_src_fid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(src_pres, "present");

        // Remove the synthetic row and confirm clean restore leaves 0 phantom rows.
        db.conn
            .execute("DELETE FROM files WHERE id = ?1", params![dup_src_fid])
            .unwrap();
        let ok = db
            .restore_retained(&RestoreRetainedRequest {
                op_group_id: "rest-nonascii-ok",
                host_id: "pc-1",
                event_id: ev_a,
                conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap();
        assert!(matches!(ok, RestoreRetainedOutcome::Restored { dry_run: false, .. }));
        let remaining_held: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM files WHERE storage_key = ?1 AND rel_path LIKE 'held/%' AND presence = 'present'",
                params![sk_hot],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining_held, 0);
    }

    #[test]
    fn rereview3_p1_greek_final_sigma_and_physical_alias_rejected_in_scan_move_restore() {
        use crate::v11::V11MoveFileRequest;

        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let warm_root = dir.path().join("warm");
        let db = V11Database::create_in_memory().unwrap();
        db.upsert_host("pc-1", "Main PC", "windows").unwrap();
        let sk_hot = seed_storage(
            &db,
            "pc-1",
            "hot_1",
            &hot_root,
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            "vol-hot-1",
        );
        seed_storage(
            &db,
            "pc-1",
            "warm_1",
            &warm_root,
            StorageTier::Warm,
            AccessMode::Managed,
            BackupMode::None,
            "vol-warm-1",
        );

        // Greek uppercase `ΑΣ/a.jpg` vs lowercase `ασ/a.jpg` (word-final Σ -> ς in str::to_lowercase!)
        let upper_held = "\u{0391}\u{03A3}/a.jpg";
        let lower_held = "\u{03B1}\u{03C3}/a.jpg";
        let final_sigma_held = "\u{03B1}\u{03C2}/a.jpg";
        assert!(rel_paths_case_eq(upper_held, lower_held));
        assert!(rel_paths_case_eq(upper_held, final_sigma_held));

        let payload = b"greek-sigma-payload";
        let (fid_a, _, _, hash_a) =
            seed_file(&db, "hot_1", &hot_root, "2026/a.jpg", payload, None);
        let (fid_other, _, _, _) =
            seed_file(&db, "warm_1", &warm_root, "2026/other.jpg", payload, None);

        let ev_a = db
            .put_to_retention(&PutToRetentionRequest {
                op_group_id: "put-sigma",
                host_id: "pc-1",
                file_id: fid_a,
                kind: RetentionKind::Quarantine,
                held_rel_path: upper_held,
                reason: "sigma test",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap()
            .event_id
            .unwrap();

        #[cfg(windows)]
        assert!(
            hot_root.join(lower_held).exists(),
            "sanity check: Windows treats ΑΣ/a.jpg and ασ/a.jpg as the same path"
        );

        // 1. Scan registration at `ασ/a.jpg` MUST be rejected!
        let run_scan = db.start_scan_run("hot_1", "incremental").unwrap();
        let err_scan = db
            .upsert_scanned_batch(
                &[UpsertFileInput {
                    storage_id: "hot_1".into(),
                    rel_path: lower_held.into(),
                    file_name: "a.jpg".into(),
                    file_stem: "a".into(),
                    ext: ".jpg".into(),
                    byte_size: payload.len() as u64,
                    mtime_ns: 1_700_000_000_000_000_000,
                    ctime_ns: None,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: hash_a,
                    partial_hash: None,
                    media_kind: MediaKind::Image,
                    format: "jpg".into(),
                    role: FileRole::Original,
                    metadata: None,
                }],
                run_scan,
            )
            .unwrap_err()
            .to_string();
        assert!(err_scan.contains("reserved by active retained"), "got: {err_scan}");

        // 2. Move of same-content `other.jpg` into `ασ/a.jpg` (physical held file present) -> rejected!
        let err_mv1 = db
            .move_file(&V11MoveFileRequest {
                op_group_id: "mv-sigma-present",
                host_id: "pc-1",
                file_id: fid_other,
                dst_storage_id: "hot_1",
                dst_rel_path: lower_held,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap_err()
            .to_string();
        assert!(err_mv1.contains("reserved by active retained"), "got: {err_mv1}");
        assert_eq!(fs::read(warm_root.join("2026/other.jpg")).unwrap(), payload);

        // 3. Move of same-content `other.jpg` into `ασ/a.jpg` when physical held file is missing -> rejected!
        let stashed = dir.path().join("stashed_sigma.jpg");
        fs::rename(hot_root.join(upper_held), &stashed).unwrap();
        let err_mv2 = db
            .move_file(&V11MoveFileRequest {
                op_group_id: "mv-sigma-missing",
                host_id: "pc-1",
                file_id: fid_other,
                dst_storage_id: "hot_1",
                dst_rel_path: lower_held,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap_err()
            .to_string();
        assert!(err_mv2.contains("reserved by active retained"), "got: {err_mv2}");
        assert_eq!(fs::read(warm_root.join("2026/other.jpg")).unwrap(), payload);
        fs::rename(&stashed, hot_root.join(upper_held)).unwrap();

        // 4. Restore ev_a -> succeeds cleanly and NO phantom present row remains at `ασ/a.jpg` or `ΑΣ/a.jpg`!
        let ok = db
            .restore_retained(&RestoreRetainedRequest {
                op_group_id: "rest-sigma-ok",
                host_id: "pc-1",
                event_id: ev_a,
                conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap();
        assert!(matches!(ok, RestoreRetainedOutcome::Restored { dry_run: false, .. }));
        assert_eq!(fs::read(hot_root.join("2026/a.jpg")).unwrap(), payload);
        let phantom_count: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM files WHERE storage_key = ?1 AND rel_path != '2026/a.jpg' AND presence = 'present'",
                params![sk_hot],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(phantom_count, 0);
    }

    #[cfg(windows)]
    #[test]
    fn issue91_windows_retained_names_present_and_missing() {
        for (held, other, alias) in [
            ("held/Straße.jpg", "held/STRASSE.jpg", false),
            ("held/É.jpg", "held/é.jpg", true),
            ("held/ΑΣ.jpg", "held/ασ.jpg", true),
        ] {
            for missing in [false, true] {
                check_windows_reservation(held, other, alias, missing);
            }
        }
    }

    #[cfg(windows)]
    fn check_windows_reservation(held: &str, other: &str, alias: bool, missing: bool) {
        let dir = tempdir().unwrap();
        let root = dir.path().join("hot");
        let warm = dir.path().join("warm");
        let db = V11Database::create_in_memory().unwrap();
        db.upsert_host("pc-1", "PC", "windows").unwrap();
        let sk = seed_storage(
            &db,
            "pc-1",
            "hot",
            &root,
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            "vol-hot",
        );
        seed_storage(
            &db,
            "pc-1",
            "warm",
            &warm,
            StorageTier::Warm,
            AccessMode::Managed,
            BackupMode::None,
            "vol-warm",
        );

        let retain = |src: &str, dst: &str, data: &[u8]| {
            let (fid, _, _, _) = seed_file(&db, "hot", &root, src, data, None);
            db.put_to_retention(&PutToRetentionRequest {
                op_group_id: "put",
                host_id: "pc-1",
                file_id: fid,
                kind: RetentionKind::Quarantine,
                held_rel_path: dst,
                reason: "test",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap()
            .event_id
            .unwrap()
        };
        let event = retain("a.jpg", held, b"original");
        let second = retain("b.jpg", "held/b.jpg", b"restore");
        let (fid, _, _, _) = seed_file(&db, "warm", &warm, "move.jpg", b"move", None);
        let path = root.join(held);
        let target = root.join(other);
        let stash = dir.path().join("stash");
        // Probe the filesystem independently of the catalog comparator.
        if target.try_exists().unwrap() {
            assert!(same_file::is_same_file(&path, &target).unwrap());
            assert!(alias);
        } else {
            fs::File::create_new(&target).unwrap();
            assert!(!same_file::is_same_file(&path, &target).unwrap());
            fs::remove_file(&target).unwrap();
        }
        if missing {
            fs::rename(&path, &stash).unwrap();
        }
        let restore = |event_id, conflict_choice, dry_run| {
            db.restore_retained(&RestoreRetainedRequest {
                op_group_id: "restore",
                host_id: "pc-1",
                event_id,
                conflict_choice,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run,
            })
            .unwrap()
        };
        let alternate = || RestoreConflictChoice::RestoreToAlternate {
            dst_storage_id: "hot".into(),
            dst_rel_path: other.into(),
        };
        let move_to = |dry_run| {
            db.move_file(&crate::v11::V11MoveFileRequest {
                op_group_id: "move",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "hot",
                dst_rel_path: other,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run,
            })
        };

        let before = db.conn.total_changes();
        if !alias && !missing {
            // Distinct names must not bypass the physical identity guard.
            fs::hard_link(&path, &target).unwrap();
            let err = move_to(true).unwrap_err().to_string();
            assert!(
                err.contains("same physical file as active retained"),
                "{err}"
            );
            fs::remove_file(&target).unwrap();
        }
        let existed = target.try_exists().unwrap();
        eprintln!("{held} / {other}: missing={missing}, target exists={existed}");
        let planned = move_to(true);
        let restored = restore(second, alternate(), true);
        assert_eq!(db.conn.total_changes(), before);
        assert_eq!(target.try_exists().unwrap(), existed);
        assert_eq!(path.try_exists().unwrap(), !missing);
        assert_eq!(
            fs::read(if missing { &stash } else { &path }).unwrap(),
            b"original"
        );
        assert_eq!(fs::read(root.join("held/b.jpg")).unwrap(), b"restore");
        assert_eq!(fs::read(warm.join("move.jpg")).unwrap(), b"move");

        if alias {
            for result in [planned, move_to(false)] {
                assert!(result
                    .unwrap_err()
                    .to_string()
                    .contains("reserved by active retained"));
            }
            for outcome in [restored, restore(second, alternate(), false)] {
                let RestoreRetainedOutcome::Conflict { reasons, .. } = outcome else {
                    panic!("expected a reservation conflict for {other}");
                };
                assert!(reasons.iter().any(|r| matches!(
                    r,
                    RestoreConflictReason::RetainedPathReserved { event_id, .. } if *event_id == event
                )));
            }
        } else {
            assert!(planned.unwrap().dry_run);
            assert!(matches!(
                restored,
                RestoreRetainedOutcome::Restored { dry_run: true, .. }
            ));
            if missing {
                assert!(matches!(
                    restore(second, alternate(), false),
                    RestoreRetainedOutcome::Restored { dry_run: false, .. }
                ));
            } else {
                move_to(false).unwrap();
                assert!(!same_file::is_same_file(&path, &target).unwrap());
            }
        }

        // Submit a scan record even for a missing alias (e.g. stale scan batch).
        let run = db.start_scan_run("hot", "incremental").unwrap();
        let (file_name, file_stem, ext) = split_rel_path_parts(other);
        let bytes: &[u8] = if alias {
            b"original"
        } else if missing {
            b"restore"
        } else {
            b"move"
        };
        let scan = db.upsert_scanned_batch(
            &[UpsertFileInput {
                storage_id: "hot".into(),
                rel_path: other.into(),
                file_name,
                file_stem,
                ext,
                byte_size: bytes.len() as u64,
                mtime_ns: 1_700_000_000_000_000_000,
                ctime_ns: None,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: blake3::hash(bytes).to_hex().to_string(),
                partial_hash: None,
                media_kind: MediaKind::Image,
                format: "jpg".into(),
                role: FileRole::Original,
                metadata: None,
            }],
            run,
        );
        if alias {
            assert!(scan
                .unwrap_err()
                .to_string()
                .contains("reserved by active retained"));
        } else {
            scan.unwrap();
        }
        if missing {
            fs::rename(&stash, &path).unwrap();
        }
        assert!(matches!(
            restore(event, RestoreConflictChoice::RequireExplicitChoice, false),
            RestoreRetainedOutcome::Restored { dry_run: false, .. }
        ));
        assert_eq!(fs::read(root.join("a.jpg")).unwrap(), b"original");
        assert!(!path.exists());
        let present = |rel: &str| {
            db.conn.query_row(
                "SELECT count(*) FROM files WHERE storage_key=?1 AND rel_path=?2 AND presence='present'",
                params![sk, rel],
                |r| r.get::<_, i64>(0),
            ).unwrap()
        };
        assert_eq!(present(held), 0);
        assert_eq!(present(other), i64::from(!alias));
        if !alias {
            assert_eq!(fs::read(target).unwrap(), bytes);
        }
    }
}
