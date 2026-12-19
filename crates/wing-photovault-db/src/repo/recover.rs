//! Interrupted-operation recovery and journal consistency checks.
//!
//! Design contract: `docs/development/schema-v11.md` §D10a/b, `docs/development/benchmarks/b9-journal.md`,
//! Issue #72 (D10b), and `GEMINI.md` safety invariants:
//! - Never judge file identity by size alone; always verify actual content hash + catalog state.
//! - Never hide `journal_history` / `journal_pending` inconsistencies by forcing terminal states.
//! - Never resume or reopen `failed` entries (retries must use a new journal ID).
//! - Never delete or overwrite a differing or unowned file; when in doubt, HOLD (`RecoverAction::Held`).
//! - Never mutate `files.presence` when a storage is offline/unmounted (`offline != missing`).
//! - `dry_run = true` performs ZERO DB writes (including `mount_probe`) and ZERO disk mutations.
//! - Every DB state transition re-verifies the entry's open state + `journal_pending` ownership
//!   inside a single `IMMEDIATE` transaction for safe concurrency and idempotency.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::Serialize;
use wing_photovault_core::copy::find_wingpv_copy_tmp_files;
use wing_photovault_core::hashing::hash_file;
use wing_photovault_core::model::HashAlgorithm;

use crate::error::{DbError, DbResult};
use crate::model::{JournalFilter, JournalOpType, JournalRow, JournalState};
use crate::repo::assets::bump_catalog_generation;
use crate::repo::journal::{
    transition_journal_state_in_tx, JournalConsistencyReport,
};
use crate::repo::retention::{
    ensure_path_not_reserved_by_retained, ensure_physical_path_not_aliased_to_retained,
    RetentionKind,
};
use crate::repo::storage::{
    ensure_path_contained_in_root, is_symlink_or_reparse, validate_safe_rel_path,
    IdentityRequirement, StoragePolicy,
};
use crate::repo::time::now_utc_ns;
use crate::repo::transfer::split_rel_path_parts;
use crate::database::{Database, FileIdentity};

/// Outcome of inspecting a single physical path on a live-probed storage mount.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EntityObservation {
    Matched { byte_size: u64, actual_hash: String },
    Missing,
    DifferentContent { byte_size: u64, actual_hash: String },
    Unavailable { reason: String },
    Unverifiable { reason: String },
}

/// Decision taken by `recover_journal` for a single open journal entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoverAction {
    FinalizedCommitted,
    RolledBack,
    ResolvedSuperseded,
    Held,
    SkippedAlreadyChanged,
}

/// Per-entry recovery outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecoverEntryReport {
    pub journal_id: i64,
    pub op_type: String,
    pub previous_state: String,
    pub resulting_state: String,
    pub action: RecoverAction,
    pub src_observation: Option<EntityObservation>,
    pub dst_observation: Option<EntityObservation>,
    pub reason: String,
}

/// Mismatch between an open `journal_history` row and its paired `journal_pending` FK row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JournalReferenceMismatch {
    pub journal_id: i64,
    pub field: String,
    pub history_value: String,
    pub pending_value: String,
}

/// Leftover artifact (e.g. unowned or unverified temporary file) preserved for safety.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RetainedArtifact {
    pub journal_id: Option<i64>,
    pub storage_id: Option<String>,
    pub path: String,
    pub reason: String,
}

/// Immutable handle representing a temporary staging file created by an internal operation.
///
/// Fields are private so external callers cannot pass arbitrary catalog originals (e.g.
/// `hot/original.jpg`) for removal. Furthermore, because `wing-photovault-db` enforces
/// `#![forbid(unsafe_code)]` and cannot perform OS-level handle-pinned atomic unlink without
/// a TOCTOU window, `recover_journal` always preserves and reports leftover temp files in
/// `retained_artifacts` instead of unlinking them by path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedTmpCandidate {
    journal_id: Option<i64>,
    storage_id: String,
    rel_path: String,
    expected_identity: Option<FileIdentity>,
}

impl OwnedTmpCandidate {
    /// Capture an owned temp candidate from an already-open regular `File` handle (crate-internal only).
    #[allow(dead_code)]
    pub(crate) fn from_open_file(
        journal_id: Option<i64>,
        storage_id: impl Into<String>,
        rel_path: impl Into<String>,
        file: &std::fs::File,
    ) -> Self {
        Self {
            journal_id,
            storage_id: storage_id.into(),
            rel_path: rel_path.into(),
            expected_identity: FileIdentity::from_file(file),
        }
    }

    /// Create a candidate with unknown/unavailable identity (will always be preserved and reported).
    #[allow(dead_code)]
    pub(crate) fn unverified(
        journal_id: Option<i64>,
        storage_id: impl Into<String>,
        rel_path: impl Into<String>,
    ) -> Self {
        Self {
            journal_id,
            storage_id: storage_id.into(),
            rel_path: rel_path.into(),
            expected_identity: None,
        }
    }
}

/// Request parameters for `Database::recover_journal`.
#[derive(Debug, Clone)]
pub struct RecoverRequest<'a> {
    pub host_id: &'a str,
    pub identity_req: IdentityRequirement,
    pub dry_run: bool,
    pub scan_tmp_files: bool,
    pub limit: Option<usize>,
    pub cleanup_candidates: &'a [OwnedTmpCandidate],
}

impl<'a> RecoverRequest<'a> {
    pub fn new(host_id: &'a str) -> Self {
        Self {
            host_id,
            identity_req: IdentityRequirement::AllowUnregistered,
            dry_run: true,
            scan_tmp_files: true,
            limit: None,
            cleanup_candidates: &[],
        }
    }
}

/// Complete report of a `recover_journal` run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecoverReport {
    pub dry_run: bool,
    pub consistency: JournalConsistencyReport,
    pub reference_mismatches: Vec<JournalReferenceMismatch>,
    pub entries: Vec<RecoverEntryReport>,
    pub retained_artifacts: Vec<RetainedArtifact>,
    pub tmp_removed_count: usize,
    pub readiness_after: JournalHealthReport,
}

/// Consistency and outstanding journal entries after recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JournalHealthReport {
    pub ready: bool,
    pub open_journal_count: usize,
    pub pending_journal_count: usize,
    pub failed_journal_count: usize,
    pub consistency: JournalConsistencyReport,
    pub reference_mismatches: Vec<JournalReferenceMismatch>,
    pub blocking_reasons: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PlannedDecision {
    FinalizeMoveCommit,
    FinalizeCopyCommit,
    RollBack { reason: String },
    ResolveSuperseded { reason: String },
    Hold { reason: String },
}

fn parse_hash_algo(raw: Option<&str>) -> Option<HashAlgorithm> {
    match raw?.trim().to_ascii_lowercase().as_str() {
        "blake3" => Some(HashAlgorithm::Blake3),
        "sha256" => Some(HashAlgorithm::Sha256),
        _ => None,
    }
}

/// Extract `uncleaned_tmp='...'` paths recorded by D8/D9 in `journal_history.error_message`.
fn extract_uncleaned_tmp_markers(error_message: &str) -> Vec<String> {
    let mut out = Vec::new();
    let needle = "uncleaned_tmp='";
    let mut rest = error_message;
    while let Some(pos) = rest.find(needle) {
        let after = &rest[pos + needle.len()..];
        if let Some(end) = after.find('\'') {
            let val = &after[..end];
            if !val.is_empty() {
                out.push(val.to_string());
            }
            rest = &after[end + 1..];
        } else {
            break;
        }
    }
    out
}

fn collect_reference_mismatches(db: &Database) -> DbResult<Vec<JournalReferenceMismatch>> {
    let mut stmt = db.conn().prepare(
        "SELECT h.id,
                h.host_id, p.host_id,
                h.asset_id, p.asset_id,
                h.file_id, p.file_id,
                h.src_storage_id, sc_src.storage_key, p.src_key,
                h.dst_storage_id, sc_dst.storage_key, p.dst_key
         FROM journal_history h
         JOIN journal_pending p ON p.id = h.id
         LEFT JOIN storage_config sc_src ON sc_src.id = h.src_storage_id
         LEFT JOIN storage_config sc_dst ON sc_dst.id = h.dst_storage_id
         WHERE h.state IN ('planned', 'copied', 'verified')
         ORDER BY h.id ASC",
    )?;
    let mut rows = stmt.query([])?;
    let mut mismatches = Vec::new();
    while let Some(r) = rows.next()? {
        let id: i64 = r.get(0)?;
        let h_host: Option<String> = r.get(1)?;
        let p_host: Option<String> = r.get(2)?;
        if h_host != p_host {
            mismatches.push(JournalReferenceMismatch {
                journal_id: id,
                field: "host_id".to_string(),
                history_value: format!("{h_host:?}"),
                pending_value: format!("{p_host:?}"),
            });
        }
        let h_asset: Option<i64> = r.get(3)?;
        let p_asset: Option<i64> = r.get(4)?;
        if h_asset != p_asset {
            mismatches.push(JournalReferenceMismatch {
                journal_id: id,
                field: "asset_id".to_string(),
                history_value: format!("{h_asset:?}"),
                pending_value: format!("{p_asset:?}"),
            });
        }
        let h_file: Option<i64> = r.get(5)?;
        let p_file: Option<i64> = r.get(6)?;
        if h_file != p_file {
            mismatches.push(JournalReferenceMismatch {
                journal_id: id,
                field: "file_id".to_string(),
                history_value: format!("{h_file:?}"),
                pending_value: format!("{p_file:?}"),
            });
        }
        let h_src_id: Option<String> = r.get(7)?;
        let h_src_key: Option<i64> = r.get(8)?;
        let p_src_key: Option<i64> = r.get(9)?;
        if h_src_id.is_some() != p_src_key.is_some() || h_src_key != p_src_key {
            mismatches.push(JournalReferenceMismatch {
                journal_id: id,
                field: "src_storage".to_string(),
                history_value: format!("{h_src_id:?} (key={h_src_key:?})"),
                pending_value: format!("{p_src_key:?}"),
            });
        }
        let h_dst_id: Option<String> = r.get(10)?;
        let h_dst_key: Option<i64> = r.get(11)?;
        let p_dst_key: Option<i64> = r.get(12)?;
        if h_dst_id.is_some() != p_dst_key.is_some() || h_dst_key != p_dst_key {
            mismatches.push(JournalReferenceMismatch {
                journal_id: id,
                field: "dst_storage".to_string(),
                history_value: format!("{h_dst_id:?} (key={h_dst_key:?})"),
                pending_value: format!("{p_dst_key:?}"),
            });
        }
    }
    Ok(mismatches)
}

#[allow(clippy::too_many_arguments)]
fn observe_storage_file(
    db: &Database,
    host_id: &str,
    identity_req: IdentityRequirement,
    storage_id: &str,
    rel_path: &str,
    expected_algo: Option<&str>,
    expected_hash: Option<&str>,
    expected_size: Option<i64>,
    dry_run: bool,
) -> (EntityObservation, Option<PathBuf>) {
    if let Err(e) = validate_safe_rel_path(rel_path) {
        return (
            EntityObservation::Unavailable {
                reason: format!("unsafe relative path '{rel_path}': {e}"),
            },
            None,
        );
    }

    let assessment = match db.verify_live_for_operation(
        storage_id,
        host_id,
        StoragePolicy::ReadSource,
        identity_req,
        false,
        dry_run,
    ) {
        Ok(a) => a,
        Err(e) => {
            return (
                EntityObservation::Unavailable {
                    reason: format!("storage '{storage_id}' unavailable or failed live probe: {e}"),
                },
                None,
            );
        }
    };

    let Some(root) = assessment.root_path else {
        return (
            EntityObservation::Unavailable {
                reason: format!("storage '{storage_id}' has no mounted root path on host '{host_id}'"),
            },
            None,
        );
    };

    // Verify parent directory containment BEFORE checking `symlink_metadata`, so a missing
    // leaf under a symlink/junction pointing outside `root` is reported as `Unavailable` (Held),
    // never `Missing`.
    if let Err(e) = ensure_path_contained_in_root(&root, rel_path, false) {
        return (
            EntityObservation::Unavailable {
                reason: format!(
                    "parent path of '{rel_path}' escaped mount root '{}' (possible symlink/junction): {e}",
                    root.display()
                ),
            },
            Some(root),
        );
    }

    let candidate = root.join(rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
    let meta = match fs::symlink_metadata(&candidate) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (EntityObservation::Missing, Some(root));
        }
        Err(e) => {
            return (
                EntityObservation::Unavailable {
                    reason: format!("failed to inspect '{}': {e}", candidate.display()),
                },
                Some(root),
            );
        }
    };

    if is_symlink_or_reparse(&meta) || !meta.is_file() {
        return (
            EntityObservation::Unavailable {
                reason: format!("path '{}' is a symlink/reparse point or not a regular file", candidate.display()),
            },
            Some(root),
        );
    }

    if let Err(e) = ensure_path_contained_in_root(&root, rel_path, true) {
        return (
            EntityObservation::Unavailable {
                reason: format!("path '{}' escaped mount root '{}': {e}", candidate.display(), root.display()),
            },
            Some(root),
        );
    }

    let Some(algo) = parse_hash_algo(expected_algo) else {
        return (
            EntityObservation::Unverifiable {
                reason: format!("missing or unsupported hash algorithm ({expected_algo:?})"),
            },
            Some(root),
        );
    };
    let Some(exp_hash) = expected_hash.filter(|s| !s.is_empty()) else {
        return (
            EntityObservation::Unverifiable {
                reason: "missing expected_hash in journal entry".to_string(),
            },
            Some(root),
        );
    };

    let hashed = match hash_file(&candidate, algo, false) {
        Ok(h) => h,
        Err(e) => {
            return (
                EntityObservation::Unavailable {
                    reason: format!("failed to hash '{}': {e}", candidate.display()),
                },
                Some(root),
            );
        }
    };

    if let Some(exp_sz) = expected_size {
        if exp_sz >= 0 && hashed.bytes_read != exp_sz as u64 {
            return (
                EntityObservation::DifferentContent {
                    byte_size: hashed.bytes_read,
                    actual_hash: hashed.hash_hex,
                },
                Some(root),
            );
        }
    }

    if hashed.hash_hex == exp_hash {
        (
            EntityObservation::Matched {
                byte_size: hashed.bytes_read,
                actual_hash: hashed.hash_hex,
            },
            Some(root),
        )
    } else {
        (
            EntityObservation::DifferentContent {
                byte_size: hashed.bytes_read,
                actual_hash: hashed.hash_hex,
            },
            Some(root),
        )
    }
}

/// Observe an external (non-managed) source path for `ingest` operations (`src_storage_id IS NULL`).
///
/// Never opens paths belonging to a different host (returns `Unverifiable` -> `Held`).
fn observe_external_ingest_source(
    current_host_id: &str,
    entry_host_id: Option<&str>,
    ext_path_str: &str,
    expected_algo: Option<&str>,
    expected_hash: Option<&str>,
    expected_size: Option<i64>,
) -> EntityObservation {
    if entry_host_id != Some(current_host_id) {
        return EntityObservation::Unverifiable {
            reason: format!(
                "external ingest source belongs to host {entry_host_id:?}, not current host '{current_host_id}'; refusing to open cross-host path"
            ),
        };
    }
    let path = Path::new(ext_path_str);
    if !path.is_absolute() {
        return EntityObservation::Unverifiable {
            reason: format!(
                "external ingest source '{ext_path_str}' is not an absolute path; refusing to resolve against current working directory"
            ),
        };
    }
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return EntityObservation::Missing,
        Err(e) => {
            return EntityObservation::Unavailable {
                reason: format!("failed to inspect external source '{}': {e}", path.display()),
            };
        }
    };
    if is_symlink_or_reparse(&meta) || !meta.is_file() {
        return EntityObservation::Unavailable {
            reason: format!(
                "external source '{}' is a symlink/reparse point or not a regular file",
                path.display()
            ),
        };
    }
    let Some(algo) = parse_hash_algo(expected_algo) else {
        return EntityObservation::Unverifiable {
            reason: format!("missing or unsupported hash algorithm ({expected_algo:?})"),
        };
    };
    let Some(exp_hash) = expected_hash.filter(|s| !s.is_empty()) else {
        return EntityObservation::Unverifiable {
            reason: "missing expected_hash in journal entry".to_string(),
        };
    };
    let hashed = match hash_file(path, algo, false) {
        Ok(h) => h,
        Err(e) => {
            return EntityObservation::Unavailable {
                reason: format!("failed to hash external source '{}': {e}", path.display()),
            };
        }
    };
    if let Some(exp_sz) = expected_size {
        if exp_sz >= 0 && hashed.bytes_read != exp_sz as u64 {
            return EntityObservation::DifferentContent {
                byte_size: hashed.bytes_read,
                actual_hash: hashed.hash_hex,
            };
        }
    }
    if hashed.hash_hex == exp_hash {
        EntityObservation::Matched {
            byte_size: hashed.bytes_read,
            actual_hash: hashed.hash_hex,
        }
    } else {
        EntityObservation::DifferentContent {
            byte_size: hashed.bytes_read,
            actual_hash: hashed.hash_hex,
        }
    }
}

fn observe_entry_endpoints(
    db: &Database,
    host_id: &str,
    identity_req: IdentityRequirement,
    row: &JournalRow,
    dry_run: bool,
) -> (
    Option<EntityObservation>,
    Option<PathBuf>,
    Option<EntityObservation>,
    Option<PathBuf>,
) {
    let is_ingest = JournalOpType::parse_str(&row.op_type) == Some(JournalOpType::Ingest);
    let (src_obs, src_root) = match (row.src_storage_id.as_deref(), row.src_rel_path.as_deref()) {
        (Some(st), Some(rel)) => {
            let (obs, root) = observe_storage_file(
                db,
                host_id,
                identity_req,
                st,
                rel,
                row.expected_algo.as_deref(),
                row.expected_hash.as_deref(),
                row.byte_size,
                dry_run,
            );
            (Some(obs), root)
        }
        (None, Some(ext_rel)) if is_ingest => (
            Some(observe_external_ingest_source(
                host_id,
                row.host_id.as_deref(),
                ext_rel,
                row.expected_algo.as_deref(),
                row.expected_hash.as_deref(),
                row.byte_size,
            )),
            None,
        ),
        _ => (None, None),
    };
    let (dst_obs, dst_root) = match (row.dst_storage_id.as_deref(), row.dst_rel_path.as_deref()) {
        (Some(st), Some(rel)) => {
            let (obs, root) = observe_storage_file(
                db,
                host_id,
                identity_req,
                st,
                rel,
                row.expected_algo.as_deref(),
                row.expected_hash.as_deref(),
                row.byte_size,
                dry_run,
            );
            (Some(obs), root)
        }
        _ => (None, None),
    };
    (src_obs, src_root, dst_obs, dst_root)
}

/// Parse a staging filename `.wingpv-tmp-{journal_id}-{uuid}` and return `journal_id`.
fn parse_tmp_filename(file_name: &str) -> Option<i64> {
    let rest = file_name.strip_prefix(".wingpv-tmp-")?;
    let dash = rest.find('-')?;
    let id_str = &rest[..dash];
    let suffix = &rest[dash + 1..];
    if id_str.is_empty() || suffix.is_empty() {
        return None;
    }
    id_str.parse::<i64>().ok()
}

/// Recursively discover `.wingpv-tmp-{journal_id}-{uuid}` files under `root` without
/// following symlinks or Windows reparse points.
fn find_tmp_files(root: &Path) -> Vec<(Option<i64>, PathBuf)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if is_symlink_or_reparse(&meta) {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                    if let Some(jid) = parse_tmp_filename(name) {
                        out.push((Some(jid), path));
                    }
                }
            }
        }
    }
    out
}

fn check_same_physical_file_for_backup(
    row: &JournalRow,
    src_root: Option<&Path>,
    dst_root: Option<&Path>,
) -> Option<String> {
    let (Some(sr), Some(srel), Some(dr), Some(drel)) = (
        src_root,
        row.src_rel_path.as_deref(),
        dst_root,
        row.dst_rel_path.as_deref(),
    ) else {
        return None;
    };
    let sp = sr.join(srel.replace('/', std::path::MAIN_SEPARATOR_STR));
    let dp = dr.join(drel.replace('/', std::path::MAIN_SEPARATOR_STR));
    if !sp.exists() || !dp.exists() {
        return None;
    }
    match same_file::is_same_file(&sp, &dp) {
        Ok(true) => Some(format!(
            "self-backup detected: source '{}' and destination '{}' refer to the same physical file; holding",
            sp.display(),
            dp.display()
        )),
        Ok(false) => None,
        Err(e) => Some(format!(
            "failed to verify physical independence of source and destination: {e}; holding"
        )),
    }
}

fn verify_source_catalog_row(
    conn: &rusqlite::Connection,
    row: &JournalRow,
) -> DbResult<Result<(), String>> {
    let (Some(src_st), Some(src_rel), Some(file_id), Some(exp_algo), Some(exp_hash)) = (
        row.src_storage_id.as_deref(),
        row.src_rel_path.as_deref(),
        row.file_id,
        row.expected_algo.as_deref(),
        row.expected_hash.as_deref(),
    ) else {
        return Ok(Err(
            "missing source storage/path/hash metadata or file_id".to_string(),
        ));
    };
    #[allow(clippy::type_complexity)]
    let src_file: Option<(
        Option<i64>,
        Option<i64>,
        String,
        String,
        Option<String>,
        Option<String>,
    )> = conn
        .query_row(
            "SELECT f.content_id, f.asset_id, sc.id, f.rel_path, c.hash_algo, c.hash_hex
             FROM files f
             JOIN storage_config sc ON sc.storage_key = f.storage_key
             LEFT JOIN contents c ON c.id = f.content_id
             WHERE f.id = ?1",
            params![file_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?;
    let Some((Some(_), src_aid, cur_src_st, cur_src_rel, cur_algo, cur_hash)) = src_file
    else {
        return Ok(Err(format!(
            "source file #{file_id} missing or has NULL content_id"
        )));
    };
    if cur_src_st != src_st
        || cur_src_rel != src_rel
        || src_aid != row.asset_id
        || !cur_algo
            .as_deref()
            .is_some_and(|a| a.eq_ignore_ascii_case(exp_algo))
        || cur_hash.as_deref() != Some(exp_hash)
    {
        return Ok(Err(format!(
            "source file #{file_id} catalog row no longer matches journal entry (storage/path/asset_id/content hash changed); holding"
        )));
    }
    Ok(Ok(()))
}

fn dst_has_matching_catalog_file(
    db: &Database,
    dst_storage_id: &str,
    dst_rel_path: &str,
    expected_algo: Option<&str>,
    expected_hash: Option<&str>,
) -> DbResult<bool> {
    let (Some(algo), Some(hash)) = (
        expected_algo.filter(|s| !s.is_empty()),
        expected_hash.filter(|s| !s.is_empty()),
    ) else {
        return Ok(false);
    };
    let found: bool = db.conn().query_row(
        "SELECT EXISTS(
            SELECT 1 FROM files f
            JOIN storage_config sc ON sc.storage_key = f.storage_key
            JOIN contents c ON c.id = f.content_id
            WHERE sc.id = ?1
              AND f.rel_path = ?2
              AND f.presence = 'present'
              AND LOWER(c.hash_algo) = LOWER(?3)
              AND c.hash_hex = ?4
        )",
        params![dst_storage_id, dst_rel_path, algo, hash],
        |r| r.get(0),
    )?;
    Ok(found)
}

fn dst_has_retained_row(db: &Database, dst_storage_id: &str, dst_rel_path: &str) -> DbResult<bool> {
    let found: bool = db.conn().query_row(
        "SELECT EXISTS(
            SELECT 1 FROM retained r
            JOIN storage_config sc ON sc.storage_key = r.storage_key
            WHERE sc.id = ?1 AND r.held_path = ?2
        )",
        params![dst_storage_id, dst_rel_path],
        |r| r.get(0),
    )?;
    Ok(found)
}

fn plan_entry_recovery(
    db: &Database,
    row: &JournalRow,
    src_obs: Option<&EntityObservation>,
    src_root: Option<&Path>,
    dst_obs: Option<&EntityObservation>,
    dst_root: Option<&Path>,
) -> DbResult<PlannedDecision> {
    let Some(state) = JournalState::parse_str(&row.state) else {
        return Ok(PlannedDecision::Hold {
            reason: format!("unrecognized journal state '{}'", row.state),
        });
    };
    let Some(op) = JournalOpType::parse_str(&row.op_type) else {
        return Ok(PlannedDecision::Hold {
            reason: format!("unrecognized operation type '{}'", row.op_type),
        });
    };

    // Any unavailable or unverifiable entity -> hold immediately (never guess or mark missing).
    for (label, obs) in [("source", src_obs), ("destination", dst_obs)] {
        if let Some(o) = obs {
            match o {
                EntityObservation::Unavailable { reason } => {
                    return Ok(PlannedDecision::Hold {
                        reason: format!("{label} unavailable: {reason}"),
                    });
                }
                EntityObservation::Unverifiable { reason } => {
                    return Ok(PlannedDecision::Hold {
                        reason: format!("{label} unverifiable: {reason}"),
                    });
                }
                _ => {}
            }
        }
    }

    match op {
        JournalOpType::Move => match (src_obs, dst_obs) {
            (
                Some(EntityObservation::Missing),
                Some(EntityObservation::Matched { .. }),
            ) if state == JournalState::Verified => Ok(PlannedDecision::FinalizeMoveCommit),
            (
                Some(EntityObservation::Missing),
                Some(EntityObservation::Matched { .. }),
            ) => Ok(PlannedDecision::Hold {
                reason: format!(
                    "source is missing and destination matches, but journal state is '{}' (not 'verified'); holding for explicit review",
                    state.as_str()
                ),
            }),
            (Some(EntityObservation::Matched { .. }), Some(EntityObservation::Missing)) => {
                if let Err(reason) = verify_source_catalog_row(&db.conn, row)? {
                    return Ok(PlannedDecision::Hold { reason });
                }
                Ok(PlannedDecision::RollBack {
                    reason: format!(
                        "interrupted move in state '{}': source intact and destination absent; safe to roll back",
                        state.as_str()
                    ),
                })
            }
            (Some(EntityObservation::Matched { .. }), Some(EntityObservation::Matched { .. })) => {
                Ok(PlannedDecision::Hold {
                    reason: "both source and destination exist with matching verified hash; preserving original for explicit operator review".to_string(),
                })
            }
            (Some(EntityObservation::Missing), Some(EntityObservation::Missing)) => {
                Ok(PlannedDecision::Hold {
                    reason: "both source and destination are missing on online mounts; holding without committing or rolling back".to_string(),
                })
            }
            (_, Some(EntityObservation::DifferentContent { .. })) => Ok(PlannedDecision::Hold {
                reason: "destination contains differing content; refusing to overwrite or resolve"
                    .to_string(),
            }),
            (Some(EntityObservation::DifferentContent { .. }), _) => Ok(PlannedDecision::Hold {
                reason: "source contains differing content from journal expectation; holding"
                    .to_string(),
            }),
            _ => Ok(PlannedDecision::Hold {
                reason: "incomplete source/destination metadata in move journal entry".to_string(),
            }),
        },
        JournalOpType::Backup | JournalOpType::Ingest => {
            let (Some(dst_st), Some(dst_rel)) =
                (row.dst_storage_id.as_deref(), row.dst_rel_path.as_deref())
            else {
                return Ok(PlannedDecision::Hold {
                    reason: "missing destination storage/path in journal entry".to_string(),
                });
            };
            let already_in_catalog = dst_has_matching_catalog_file(
                db,
                dst_st,
                dst_rel,
                row.expected_algo.as_deref(),
                row.expected_hash.as_deref(),
            )?;

            match dst_obs {
                Some(EntityObservation::Matched { .. }) => {
                    if op == JournalOpType::Backup {
                        if let Some(reason) =
                            check_same_physical_file_for_backup(row, src_root, dst_root)
                        {
                            return Ok(PlannedDecision::Hold { reason });
                        }
                    }
                    if already_in_catalog {
                        Ok(PlannedDecision::ResolveSuperseded {
                            reason: "destination already registered in catalog and verified on disk with matching hash".to_string(),
                        })
                    } else if state == JournalState::Verified {
                        Ok(PlannedDecision::FinalizeCopyCommit)
                    } else {
                        Ok(PlannedDecision::Hold {
                            reason: format!(
                                "destination file matches expected hash on disk but journal is '{}' (not 'verified') and not yet in catalog; holding to avoid adopting unverified file",
                                state.as_str()
                            ),
                        })
                    }
                }
                Some(EntityObservation::Missing) => {
                    if !matches!(src_obs, Some(EntityObservation::Matched { .. })) {
                        return Ok(PlannedDecision::Hold {
                            reason: format!(
                                "{} destination is absent and source cannot be verified as intact; holding",
                                op.as_str()
                            ),
                        });
                    }
                    Ok(PlannedDecision::RollBack {
                        reason: format!(
                            "interrupted {} in state '{}': source intact and destination absent; safe to roll back",
                            op.as_str(),
                            state.as_str()
                        ),
                    })
                }
                Some(EntityObservation::DifferentContent { .. }) => Ok(PlannedDecision::Hold {
                    reason: "destination contains differing content; refusing to overwrite or resolve".to_string(),
                }),
                _ => Ok(PlannedDecision::Hold {
                    reason: "unable to inspect destination file".to_string(),
                }),
            }
        }
        JournalOpType::TrashPut
        | JournalOpType::Quarantine
        | JournalOpType::QuarantineToTrash
        | JournalOpType::TrashRestore
        | JournalOpType::Restore => {
            if matches!(state, JournalState::Planned | JournalState::Copied)
                && matches!(src_obs, Some(EntityObservation::Matched { .. }))
                && matches!(dst_obs, Some(EntityObservation::Missing))
            {
                let has_retained = match (row.dst_storage_id.as_deref(), row.dst_rel_path.as_deref()) {
                    (Some(s), Some(p)) => dst_has_retained_row(db, s, p)?,
                    _ => false,
                };
                if !has_retained {
                    let source = match op {
                        JournalOpType::TrashPut | JournalOpType::Quarantine => {
                            verify_source_catalog_row(&db.conn, row)?
                        }
                        _ => verify_d9_source_retained(db, row, op)?,
                    };
                    if let Err(reason) = source {
                        return Ok(PlannedDecision::Hold { reason });
                    }
                    return Ok(PlannedDecision::RollBack {
                        reason: format!(
                            "interrupted {} in state '{}': source intact, destination absent, no retained row; safe to roll back",
                            op.as_str(),
                            state.as_str()
                        ),
                    });
                }
            }
            Ok(PlannedDecision::Hold {
                reason: format!(
                    "retention operation '{}' in state '{}' requires explicit review (preserving retention_history/retained invariants)",
                    op.as_str(),
                    state.as_str()
                ),
            })
        }
        JournalOpType::TrashDelete => {
            if state == JournalState::Planned
                && matches!(src_obs, Some(EntityObservation::Matched { .. }))
            {
                if let Err(reason) = verify_d9_source_retained(db, row, op)? {
                    return Ok(PlannedDecision::Hold { reason });
                }
                return Ok(PlannedDecision::RollBack {
                    reason: "interrupted trash_delete in state 'planned': held file still intact; safe to roll back".to_string(),
                });
            }
            Ok(PlannedDecision::Hold {
                reason: format!(
                    "trash_delete in state '{}' requires explicit review (preserving retention_history/retained invariants)",
                    state.as_str()
                ),
            })
        }
        other => Ok(PlannedDecision::Hold {
            reason: format!(
                "operation type '{}' does not support automated recovery; holding for explicit review",
                other.as_str()
            ),
        }),
    }
}

/// Extract the JSON payload from `d9_recovery={...}` inside `journal_history.error_message`.
///
/// Supports trailing suffixes such as ` | commit_error: ...` appended by D9 error paths.
fn parse_d9_recovery_meta(error_message: Option<&str>) -> Option<serde_json::Value> {
    let msg = error_message?;
    let idx = msg.find("d9_recovery=")?;
    let after = &msg[idx + "d9_recovery=".len()..];
    let val = serde_json::Deserializer::from_str(after)
        .into_iter::<serde_json::Value>()
        .next()?
        .ok()?;
    val.is_object().then_some(val)
}

/// Verify that a D9 retention-source operation (`restore`, `trash_restore`,
/// `quarantine_to_trash`, `trash_delete`) still refers to a live, open `retained` +
/// `retention_history` row whose event ID, kind, storage/held path, and content digest
/// match the journal entry and `d9_recovery` metadata.
fn verify_d9_source_retained(
    db: &Database,
    row: &JournalRow,
    op: JournalOpType,
) -> DbResult<Result<(), String>> {
    let (expected_kind, id_key) = match op {
        JournalOpType::Restore => (RetentionKind::Quarantine, "event_id"),
        JournalOpType::TrashRestore => (RetentionKind::Trash, "event_id"),
        JournalOpType::QuarantineToTrash => (RetentionKind::Quarantine, "source_event_id"),
        JournalOpType::TrashDelete => (RetentionKind::Trash, "event_id"),
        _ => return Ok(Ok(())),
    };

    if row.file_id.is_some() {
        return Ok(Err(format!(
            "retention operation '{}' unexpectedly carries file_id={:?}; holding",
            op.as_str(),
            row.file_id
        )));
    }

    let Some(meta) = parse_d9_recovery_meta(row.error_message.as_deref()) else {
        return Ok(Err(format!(
            "retention operation '{}' is missing valid d9_recovery metadata; holding",
            op.as_str()
        )));
    };
    if meta.get("op").and_then(|v| v.as_str()) != Some(op.as_str()) {
        return Ok(Err(format!(
            "d9_recovery op ({:?}) does not match journal op '{}'; holding",
            meta.get("op"),
            op.as_str()
        )));
    }
    let Some(event_id) = meta.get(id_key).and_then(|v| v.as_i64()) else {
        return Ok(Err(format!(
            "d9_recovery metadata is missing integer '{id_key}' for '{}'; holding",
            op.as_str()
        )));
    };

    let Some(active) = db.get_active_retention(event_id)? else {
        return Ok(Err(format!(
            "active retained row for event_id={event_id} not found or already closed for '{}'; holding",
            op.as_str()
        )));
    };
    if active.kind != expected_kind {
        return Ok(Err(format!(
            "retained event_id={event_id} has kind '{}', expected '{}' for '{}'; holding",
            active.kind.as_str(),
            expected_kind.as_str(),
            op.as_str()
        )));
    }
    if active.original_storage != active.storage_id {
        return Ok(Err(format!(
            "retained event_id={event_id} storage mismatch between retained ('{}') and retention_history ('{}'); holding",
            active.storage_id, active.original_storage
        )));
    }
    // ActiveRetentionRow exposes retained.held_path, not the historical path.
    let history_matches: bool = db.conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM retention_history
                       WHERE event_id = ?1 AND held_path = ?2 AND outcome IS NULL)",
        params![event_id, row.src_rel_path],
        |r| r.get(0),
    )?;
    if !history_matches {
        return Ok(Err(format!(
            "retention_history.held_path for event_id={event_id} does not match journal source {:?}; holding",
            row.src_rel_path
        )));
    }
    if Some(active.storage_id.as_str()) != row.src_storage_id.as_deref()
        || Some(active.held_path.as_str()) != row.src_rel_path.as_deref()
    {
        return Ok(Err(format!(
            "retained event_id={event_id} location '{}:{}' does not match journal source '{:?}:{:?}'; holding",
            active.storage_id, active.held_path, row.src_storage_id, row.src_rel_path
        )));
    }
    if parse_hash_algo(row.expected_algo.as_deref()) != Some(active.hash_algo)
        || row.expected_hash.as_deref() != Some(active.hash_hex.as_str())
        || row.byte_size.and_then(|b| u64::try_from(b).ok()) != Some(active.bytes)
    {
        return Ok(Err(format!(
            "retained event_id={event_id} content metadata does not match journal entry; holding"
        )));
    }

    if let Some(meta_dst_st) = meta.get("dst_storage_id").and_then(|v| v.as_str()) {
        if row.dst_storage_id.as_deref() != Some(meta_dst_st) {
            return Ok(Err(format!(
                "d9_recovery dst_storage_id '{meta_dst_st}' does not match journal dst_storage_id {:?}; holding",
                row.dst_storage_id
            )));
        }
    }
    if let Some(meta_dst_rel) = meta.get("dst_rel_path").and_then(|v| v.as_str()) {
        if row.dst_rel_path.as_deref() != Some(meta_dst_rel) {
            return Ok(Err(format!(
                "d9_recovery dst_rel_path '{meta_dst_rel}' does not match journal dst_rel_path {:?}; holding",
                row.dst_rel_path
            )));
        }
    }

    let content_row: Option<(String, String, i64)> = db
        .conn
        .query_row(
            "SELECT hash_algo, hash_hex, byte_size FROM contents WHERE id = ?1",
            params![active.content_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((c_algo, c_hash, c_size)) = content_row else {
        return Ok(Err(format!(
            "retained event_id={event_id} references missing content_id={}; holding",
            active.content_id
        )));
    };
    if parse_hash_algo(Some(&c_algo)) != Some(active.hash_algo)
        || c_hash != active.hash_hex
        || u64::try_from(c_size).ok() != Some(active.bytes)
    {
        return Ok(Err(format!(
            "retained event_id={event_id} disagrees with contents row {}; holding",
            active.content_id
        )));
    }

    Ok(Ok(()))
}

enum EntryPrecondition {
    Ready,
    StateChanged(String),
    RowModified(String),
    ReferenceMismatch(String),
}

fn check_entry_still_consistent_in_tx(
    tx: &Transaction<'_>,
    expected: &JournalRow,
) -> DbResult<EntryPrecondition> {
    let journal_id = expected.id;
    #[allow(clippy::type_complexity)]
    let cur: Option<(
        String,
        String,
        String,
        Option<String>,
        Option<i64>,
        Option<i64>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<String>,
    )> = tx
        .query_row(
            "SELECT op_group_id, op_type, state, host_id, asset_id, file_id,
                    src_storage_id, src_rel_path, dst_storage_id, dst_rel_path,
                    expected_algo, expected_hash, actual_hash, byte_size, error_message
             FROM journal_history WHERE id = ?1",
            params![journal_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                    r.get(9)?,
                    r.get(10)?,
                    r.get(11)?,
                    r.get(12)?,
                    r.get(13)?,
                    r.get(14)?,
                ))
            },
        )
        .optional()?;
    let Some((
        cur_op_group_id,
        cur_op_type,
        cur_state,
        cur_host_id,
        cur_asset_id,
        cur_file_id,
        cur_src_storage_id,
        cur_src_rel_path,
        cur_dst_storage_id,
        cur_dst_rel_path,
        cur_expected_algo,
        cur_expected_hash,
        cur_actual_hash,
        cur_byte_size,
        cur_error_message,
    )) = cur
    else {
        return Ok(EntryPrecondition::StateChanged("missing".to_string()));
    };
    if cur_state != expected.state {
        return Ok(EntryPrecondition::StateChanged(cur_state));
    }
    if cur_op_group_id != expected.op_group_id
        || cur_op_type != expected.op_type
        || cur_host_id != expected.host_id
        || cur_asset_id != expected.asset_id
        || cur_file_id != expected.file_id
        || cur_src_storage_id != expected.src_storage_id
        || cur_src_rel_path != expected.src_rel_path
        || cur_dst_storage_id != expected.dst_storage_id
        || cur_dst_rel_path != expected.dst_rel_path
        || cur_expected_algo != expected.expected_algo
        || cur_expected_hash != expected.expected_hash
        || cur_actual_hash != expected.actual_hash
        || cur_byte_size != expected.byte_size
        || cur_error_message != expected.error_message
    {
        return Ok(EntryPrecondition::RowModified(cur_state));
    }

    #[allow(clippy::type_complexity)]
    let paired: Option<(
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<String>,
        Option<i64>,
        Option<i64>,
        Option<String>,
        Option<i64>,
        Option<i64>,
    )> = tx
        .query_row(
            "SELECT h.host_id, p.host_id,
                    h.asset_id, p.asset_id,
                    h.file_id, p.file_id,
                    h.src_storage_id, sc_src.storage_key, p.src_key,
                    h.dst_storage_id, sc_dst.storage_key, p.dst_key
             FROM journal_history h
             JOIN journal_pending p ON p.id = h.id
             LEFT JOIN storage_config sc_src ON sc_src.id = h.src_storage_id
             LEFT JOIN storage_config sc_dst ON sc_dst.id = h.dst_storage_id
             WHERE h.id = ?1",
            params![journal_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                    r.get(9)?,
                    r.get(10)?,
                    r.get(11)?,
                ))
            },
        )
        .optional()?;

    let Some((
        h_host,
        p_host,
        h_asset,
        p_asset,
        h_file,
        p_file,
        h_src_id,
        h_src_key,
        p_src_key,
        h_dst_id,
        h_dst_key,
        p_dst_key,
    )) = paired
    else {
        return Ok(EntryPrecondition::ReferenceMismatch(
            "journal_pending row disappeared before terminal transition; holding".to_string(),
        ));
    };

    if h_host != p_host
        || h_asset != p_asset
        || h_file != p_file
        || h_src_id.is_some() != p_src_key.is_some()
        || h_src_key != p_src_key
        || h_dst_id.is_some() != p_dst_key.is_some()
        || h_dst_key != p_dst_key
    {
        return Ok(EntryPrecondition::ReferenceMismatch(
            "journal_history/journal_pending reference mismatch detected right before commit; preserving both rows and holding".to_string(),
        ));
    }

    Ok(EntryPrecondition::Ready)
}

fn check_dst_not_reserved_or_aliased_in_tx(
    conn: &rusqlite::Connection,
    dst_sk: i64,
    dst_st: &str,
    dst_root: Option<&Path>,
    dst_rel: &str,
) -> Option<String> {
    if let Err(e) = ensure_path_not_reserved_by_retained(conn, dst_sk, dst_st, dst_rel) {
        return Some(format!(
            "destination '{dst_st}:{dst_rel}' is reserved by an active retained entry: {e}"
        ));
    }
    if let Some(root) = dst_root {
        let target_path = root.join(dst_rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        if let Err(e) = ensure_physical_path_not_aliased_to_retained(
            conn,
            dst_sk,
            dst_st,
            root,
            &target_path,
        ) {
            return Some(format!(
                "destination '{dst_st}:{dst_rel}' is physically aliased to an active retained entry: {e}"
            ));
        }
    }
    None
}

struct MoveCommitPlan {
    dst_sk: i64,
    file_id: i64,
    src_aid: Option<i64>,
    existing_dst_fid: Option<i64>,
}

/// Read-only precondition check shared between `dry_run` preview and the `IMMEDIATE` tx
/// commit in `apply_finalize_move_commit`.
fn check_move_commit_preconditions(
    conn: &rusqlite::Connection,
    row: &JournalRow,
    dst_root: Option<&Path>,
) -> DbResult<Result<MoveCommitPlan, String>> {
    let (
        Some(src_st),
        Some(src_rel),
        Some(dst_st),
        Some(dst_rel),
        Some(file_id),
        Some(exp_algo),
        Some(exp_hash),
    ) = (
        row.src_storage_id.as_deref(),
        row.src_rel_path.as_deref(),
        row.dst_storage_id.as_deref(),
        row.dst_rel_path.as_deref(),
        row.file_id,
        row.expected_algo.as_deref(),
        row.expected_hash.as_deref(),
    )
    else {
        return Ok(Err(
            "missing source/destination/hash metadata or file_id for move finalization".to_string(),
        ));
    };

    let Some(dst_sk): Option<i64> = conn
        .query_row(
            "SELECT storage_key FROM storage_config WHERE id = ?1",
            params![dst_st],
            |r| r.get(0),
        )
        .optional()?
    else {
        return Ok(Err(format!(
            "destination storage '{dst_st}' not found in storage_config"
        )));
    };

    #[allow(clippy::type_complexity)]
    let src_file: Option<(
        Option<i64>,
        Option<i64>,
        String,
        String,
        Option<String>,
        Option<String>,
    )> = conn
        .query_row(
            "SELECT f.content_id, f.asset_id, sc.id, f.rel_path, c.hash_algo, c.hash_hex
             FROM files f
             JOIN storage_config sc ON sc.storage_key = f.storage_key
             LEFT JOIN contents c ON c.id = f.content_id
             WHERE f.id = ?1",
            params![file_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?;
    let Some((Some(src_cid), src_aid, cur_src_st, cur_src_rel, cur_algo, cur_hash)) = src_file
    else {
        return Ok(Err(format!(
            "source file #{file_id} missing or has NULL content_id"
        )));
    };
    if cur_src_st != src_st
        || cur_src_rel != src_rel
        || src_aid != row.asset_id
        || !cur_algo
            .as_deref()
            .is_some_and(|a| a.eq_ignore_ascii_case(exp_algo))
        || cur_hash.as_deref() != Some(exp_hash)
    {
        return Ok(Err(format!(
            "source file #{file_id} catalog row no longer matches journal entry (storage/path/asset_id/content hash changed); holding"
        )));
    }

    if let Some(reason) =
        check_dst_not_reserved_or_aliased_in_tx(conn, dst_sk, dst_st, dst_root, dst_rel)
    {
        return Ok(Err(reason));
    }

    let existing_dst: Option<(i64, Option<i64>)> = conn
        .query_row(
            "SELECT id, content_id FROM files WHERE storage_key = ?1 AND rel_path = ?2 AND id != ?3",
            params![dst_sk, dst_rel, file_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;

    let existing_dst_fid = match existing_dst {
        Some((dst_fid, Some(other_cid))) if other_cid != src_cid => {
            return Ok(Err(format!(
                "destination '{dst_st}:{dst_rel}' (file #{dst_fid}) references differing content_id {other_cid} (expected {src_cid})"
            )));
        }
        Some((dst_fid, None)) => {
            return Ok(Err(format!(
                "destination '{dst_st}:{dst_rel}' (file #{dst_fid}) has NULL content_id; holding"
            )));
        }
        Some((dst_fid, Some(_))) => Some(dst_fid),
        None => None,
    };

    Ok(Ok(MoveCommitPlan {
        dst_sk,
        file_id,
        src_aid,
        existing_dst_fid,
    }))
}

struct CopyCommitPlan {
    dst_sk: i64,
    content_id: i64,
    asset_id: Option<i64>,
    target_role: &'static str,
    existing_dst_fid: Option<i64>,
}

/// Read-only precondition check shared between `dry_run` preview and the `IMMEDIATE` tx
/// commit in `apply_finalize_copy_commit`.
fn check_copy_commit_preconditions(
    conn: &rusqlite::Connection,
    row: &JournalRow,
    observed_hash: &str,
    dst_root: Option<&Path>,
) -> DbResult<Result<CopyCommitPlan, String>> {
    let (Some(dst_st), Some(dst_rel), Some(algo)) = (
        row.dst_storage_id.as_deref(),
        row.dst_rel_path.as_deref(),
        row.expected_algo.as_deref(),
    ) else {
        return Ok(Err(
            "missing destination metadata for copy finalization".to_string(),
        ));
    };

    let Some(dst_sk): Option<i64> = conn
        .query_row(
            "SELECT storage_key FROM storage_config WHERE id = ?1",
            params![dst_st],
            |r| r.get(0),
        )
        .optional()?
    else {
        return Ok(Err(format!(
            "destination storage '{dst_st}' not found in storage_config"
        )));
    };

    let Some(content_id): Option<i64> = conn
        .query_row(
            "SELECT id FROM contents WHERE LOWER(hash_algo) = LOWER(?1) AND hash_hex = ?2",
            params![algo, observed_hash],
            |r| r.get(0),
        )
        .optional()?
    else {
        return Ok(Err(format!(
            "matching content row ({algo}:{observed_hash}) does not exist yet; holding for explicit re-scan/review"
        )));
    };

    if let Some(reason) =
        check_dst_not_reserved_or_aliased_in_tx(conn, dst_sk, dst_st, dst_root, dst_rel)
    {
        return Ok(Err(reason));
    }

    let target_role = if JournalOpType::parse_str(&row.op_type) == Some(JournalOpType::Backup) {
        "backup"
    } else {
        "original"
    };
    let asset_id: Option<i64> = conn
        .query_row(
            "SELECT asset_id FROM asset_contents WHERE content_id = ?1",
            params![content_id],
            |r| r.get(0),
        )
        .optional()?
        .or(row.asset_id);

    let existing_dst: Option<(i64, Option<i64>)> = conn
        .query_row(
            "SELECT id, content_id FROM files WHERE storage_key = ?1 AND rel_path = ?2",
            params![dst_sk, dst_rel],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;

    let existing_dst_fid = match existing_dst {
        Some((dst_fid, Some(other_cid))) if other_cid != content_id => {
            return Ok(Err(format!(
                "destination '{dst_st}:{dst_rel}' (file #{dst_fid}) references differing content_id {other_cid}"
            )));
        }
        Some((dst_fid, None)) => {
            return Ok(Err(format!(
                "destination '{dst_st}:{dst_rel}' (file #{dst_fid}) has NULL content_id; holding"
            )));
        }
        Some((dst_fid, Some(_))) => Some(dst_fid),
        None => None,
    };

    Ok(Ok(CopyCommitPlan {
        dst_sk,
        content_id,
        asset_id,
        target_role,
        existing_dst_fid,
    }))
}

fn apply_finalize_move_commit(
    db: &Database,
    host_id: &str,
    identity_req: IdentityRequirement,
    row: &JournalRow,
) -> DbResult<(RecoverAction, String, String)> {
    let now = now_utc_ns()?;
    let (Some(dst_st), Some(dst_rel)) =
        (row.dst_storage_id.as_deref(), row.dst_rel_path.as_deref())
    else {
        return Ok((
            RecoverAction::Held,
            row.state.clone(),
            "missing destination storage/path for move finalization".to_string(),
        ));
    };

    let tx = Transaction::new_unchecked(&db.conn, TransactionBehavior::Immediate)?;
    match check_entry_still_consistent_in_tx(&tx, row)? {
        EntryPrecondition::Ready => {}
        EntryPrecondition::StateChanged(cur) => {
            return Ok((
                RecoverAction::SkippedAlreadyChanged,
                cur,
                "journal entry state changed concurrently before recovery commit".to_string(),
            ));
        }
        EntryPrecondition::RowModified(cur) => {
            return Ok((
                RecoverAction::SkippedAlreadyChanged,
                cur,
                "journal entry fields changed concurrently before recovery commit".to_string(),
            ));
        }
        EntryPrecondition::ReferenceMismatch(reason) => {
            return Ok((RecoverAction::Held, row.state.clone(), reason));
        }
    }

    // Re-observe live endpoints under the write lock (dry_run=true -> zero nested DB writes)
    // to defend against destination disappearing or being replaced between plan and commit.
    let (src_obs, src_root, dst_obs, dst_root) =
        observe_entry_endpoints(db, host_id, identity_req, row, true);
    let replanned = plan_entry_recovery(
        db,
        row,
        src_obs.as_ref(),
        src_root.as_deref(),
        dst_obs.as_ref(),
        dst_root.as_deref(),
    )?;
    if replanned != PlannedDecision::FinalizeMoveCommit {
        return Ok((
            RecoverAction::Held,
            row.state.clone(),
            format!("pre-commit re-verification changed move recovery decision ({replanned:?}); holding"),
        ));
    }
    let Some(EntityObservation::Matched { actual_hash, .. }) = dst_obs.as_ref() else {
        return Ok((
            RecoverAction::Held,
            row.state.clone(),
            "destination is no longer matched at commit time; holding".to_string(),
        ));
    };
    let observed_hash = actual_hash.as_str();

    let plan = match check_move_commit_preconditions(&tx, row, dst_root.as_deref())? {
        Ok(p) => p,
        Err(reason) => return Ok((RecoverAction::Held, row.state.clone(), reason)),
    };

    let note = match plan.existing_dst_fid {
        Some(dst_fid) => {
            transition_journal_state_in_tx(
                &tx,
                row.id,
                JournalState::Committed,
                Some(observed_hash),
                Some("recovered: finalized verified move after source removal (merged into existing matching dst file)"),
                now,
            )?;
            tx.execute(
                "UPDATE files SET asset_id = ?1, presence = 'present', updated_at = ?2, last_seen_at = ?2, last_verified_at = ?2 WHERE id = ?3",
                params![plan.src_aid, now, dst_fid],
            )?;
            tx.execute("DELETE FROM files WHERE id = ?1", params![plan.file_id])?;
            format!("recovered verified move by merging into matching dst file #{dst_fid}")
        }
        None => {
            transition_journal_state_in_tx(
                &tx,
                row.id,
                JournalState::Committed,
                Some(observed_hash),
                Some("recovered: finalized verified move after source removal"),
                now,
            )?;
            let (file_name, file_stem, ext) = split_rel_path_parts(dst_rel);
            tx.execute(
                "UPDATE files
                 SET storage_key = ?1, rel_path = ?2, file_name = ?3, file_stem = ?4, ext = ?5,
                     presence = 'present', updated_at = ?6, last_seen_at = ?6, last_verified_at = ?6
                 WHERE id = ?7",
                params![
                    plan.dst_sk,
                    dst_rel,
                    file_name,
                    file_stem,
                    ext,
                    now,
                    plan.file_id
                ],
            )?;
            format!(
                "recovered verified move by relocating file #{} to '{dst_st}:{dst_rel}'",
                plan.file_id
            )
        }
    };

    let _ = bump_catalog_generation(&tx)?;
    tx.commit()?;
    Ok((RecoverAction::FinalizedCommitted, "committed".to_string(), note))
}

fn apply_finalize_copy_commit(
    db: &Database,
    host_id: &str,
    identity_req: IdentityRequirement,
    row: &JournalRow,
) -> DbResult<(RecoverAction, String, String)> {
    let now = now_utc_ns()?;
    let (Some(dst_st), Some(dst_rel)) =
        (row.dst_storage_id.as_deref(), row.dst_rel_path.as_deref())
    else {
        return Ok((
            RecoverAction::Held,
            row.state.clone(),
            "missing destination metadata for copy finalization".to_string(),
        ));
    };

    let tx = Transaction::new_unchecked(&db.conn, TransactionBehavior::Immediate)?;
    match check_entry_still_consistent_in_tx(&tx, row)? {
        EntryPrecondition::Ready => {}
        EntryPrecondition::StateChanged(cur) => {
            return Ok((
                RecoverAction::SkippedAlreadyChanged,
                cur,
                "journal entry state changed concurrently before recovery commit".to_string(),
            ));
        }
        EntryPrecondition::RowModified(cur) => {
            return Ok((
                RecoverAction::SkippedAlreadyChanged,
                cur,
                "journal entry fields changed concurrently before recovery commit".to_string(),
            ));
        }
        EntryPrecondition::ReferenceMismatch(reason) => {
            return Ok((RecoverAction::Held, row.state.clone(), reason));
        }
    }

    // Re-observe live endpoints under the write lock (dry_run=true -> zero nested DB writes).
    let (src_obs, src_root, dst_obs, dst_root) =
        observe_entry_endpoints(db, host_id, identity_req, row, true);
    let replanned = plan_entry_recovery(
        db,
        row,
        src_obs.as_ref(),
        src_root.as_deref(),
        dst_obs.as_ref(),
        dst_root.as_deref(),
    )?;
    if replanned != PlannedDecision::FinalizeCopyCommit {
        return Ok((
            RecoverAction::Held,
            row.state.clone(),
            format!("pre-commit re-verification changed copy recovery decision ({replanned:?}); holding"),
        ));
    }
    let Some(EntityObservation::Matched {
        actual_hash,
        byte_size,
    }) = dst_obs.as_ref()
    else {
        return Ok((
            RecoverAction::Held,
            row.state.clone(),
            "destination is no longer matched at commit time; holding".to_string(),
        ));
    };
    let observed_hash = actual_hash.as_str();
    let observed_size = *byte_size;

    let plan = match check_copy_commit_preconditions(&tx, row, observed_hash, dst_root.as_deref())? {
        Ok(p) => p,
        Err(reason) => return Ok((RecoverAction::Held, row.state.clone(), reason)),
    };

    match plan.existing_dst_fid {
        Some(dst_fid) => {
            tx.execute(
                "UPDATE files
                 SET asset_id = COALESCE(?1, asset_id),
                     role = ?2,
                     presence = 'present',
                     updated_at = ?3,
                     last_seen_at = ?3,
                     last_verified_at = ?3
                 WHERE id = ?4",
                params![plan.asset_id, plan.target_role, now, dst_fid],
            )?;
        }
        None => {
            let (file_name, file_stem, ext) = split_rel_path_parts(dst_rel);
            let mtime_ns = row
                .file_id
                .and_then(|fid| {
                    tx.query_row("SELECT mtime_ns FROM files WHERE id = ?1", params![fid], |r| {
                        r.get::<_, i64>(0)
                    })
                    .ok()
                })
                .unwrap_or(now);
            tx.execute(
                "INSERT INTO files (
                    storage_key, rel_path, file_name, file_stem, ext, byte_size, mtime_ns,
                    content_id, asset_id, role, presence, created_at, updated_at, last_seen_at, last_verified_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'present', ?11, ?11, ?11, ?11)",
                params![
                    plan.dst_sk,
                    dst_rel,
                    file_name,
                    file_stem,
                    ext,
                    observed_size as i64,
                    mtime_ns,
                    plan.content_id,
                    plan.asset_id,
                    plan.target_role,
                    now
                ],
            )?;
        }
    }

    transition_journal_state_in_tx(
        &tx,
        row.id,
        JournalState::Committed,
        Some(observed_hash),
        Some("recovered: finalized verified copy into catalog"),
        now,
    )?;
    let _ = bump_catalog_generation(&tx)?;
    tx.commit()?;
    Ok((
        RecoverAction::FinalizedCommitted,
        "committed".to_string(),
        format!("recovered verified {} at '{dst_st}:{dst_rel}'", row.op_type),
    ))
}

fn apply_terminal_transition(
    db: &Database,
    host_id: &str,
    identity_req: IdentityRequirement,
    row: &JournalRow,
    target_state: JournalState,
    action: RecoverAction,
    reason: &str,
) -> DbResult<(RecoverAction, String, String)> {
    let now = now_utc_ns()?;
    let tx = Transaction::new_unchecked(&db.conn, TransactionBehavior::Immediate)?;
    match check_entry_still_consistent_in_tx(&tx, row)? {
        EntryPrecondition::Ready => {}
        EntryPrecondition::StateChanged(cur) => {
            return Ok((
                RecoverAction::SkippedAlreadyChanged,
                cur,
                "journal entry state changed concurrently before recovery transition".to_string(),
            ));
        }
        EntryPrecondition::RowModified(cur) => {
            return Ok((
                RecoverAction::SkippedAlreadyChanged,
                cur,
                "journal entry fields changed concurrently before recovery transition".to_string(),
            ));
        }
        EntryPrecondition::ReferenceMismatch(reason) => {
            return Ok((RecoverAction::Held, row.state.clone(), reason));
        }
    }

    // Re-observe live endpoints and DB grounds under the write lock before transitioning
    // to RollBack or ResolveSuperseded (catches dst appearing or catalog row turning missing).
    let (src_obs, src_root, dst_obs, dst_root) =
        observe_entry_endpoints(db, host_id, identity_req, row, true);
    let replanned = plan_entry_recovery(
        db,
        row,
        src_obs.as_ref(),
        src_root.as_deref(),
        dst_obs.as_ref(),
        dst_root.as_deref(),
    )?;
    let still_matches = matches!(
        (target_state, &replanned),
        (JournalState::RolledBack, PlannedDecision::RollBack { .. })
            | (JournalState::Resolved, PlannedDecision::ResolveSuperseded { .. })
    );
    if !still_matches {
        return Ok((
            RecoverAction::Held,
            row.state.clone(),
            format!(
                "pre-transition re-verification changed recovery decision from {:?} to {replanned:?}; holding",
                target_state.as_str()
            ),
        ));
    }

    transition_journal_state_in_tx(&tx, row.id, target_state, None, Some(reason), now)?;
    tx.commit()?;
    Ok((action, target_state.as_str().to_string(), reason.to_string()))
}

impl Database {
    /// Check for unresolved operations and inconsistent journal records.
    ///
    /// - `ready` is `true` ONLY when there are 0 open operations, 0 pending rows,
    ///   0 consistency discrepancies, and 0 history/pending reference mismatches.
    /// - `failed_journal_count` is reported separately for operator review and does NOT
    ///   get automatically cleared or resumed.
    pub fn check_journal_health(&self) -> DbResult<JournalHealthReport> {
        let consistency = self.verify_journal_pending_consistency()?;
        let reference_mismatches = collect_reference_mismatches(self)?;
        let failed_journal_count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM journal_history WHERE state = 'failed'",
            [],
            |r| r.get(0),
        )?;

        let mut blocking_reasons = Vec::new();
        if !consistency.only_in_history.is_empty() {
            blocking_reasons.push(format!(
                "open journal_history entry/entries missing journal_pending: {:?}",
                consistency.only_in_history
            ));
        }
        if !consistency.only_in_pending.is_empty() {
            blocking_reasons.push(format!(
                "stray journal_pending entry/entries with non-open journal_history: {:?}",
                consistency.only_in_pending
            ));
        }
        if !reference_mismatches.is_empty() {
            blocking_reasons.push(format!(
                "{} reference mismatch(es) between journal_history and journal_pending",
                reference_mismatches.len()
            ));
        }
        if !consistency.open_history_ids.is_empty() {
            blocking_reasons.push(format!(
                "{} unresolved open journal operation(s): {:?}",
                consistency.open_history_ids.len(),
                consistency.open_history_ids
            ));
        }

        let ready = blocking_reasons.is_empty();
        Ok(JournalHealthReport {
            ready,
            open_journal_count: consistency.open_history_ids.len(),
            pending_journal_count: consistency.pending_ids.len(),
            failed_journal_count: failed_journal_count as usize,
            consistency,
            reference_mismatches,
            blocking_reasons,
        })
    }

    /// Reconcile interrupted open operations (`planned`, `copied`, `verified`) against actual
    /// on-disk hashes and live-probed D3a storage mounts.
    pub fn recover_journal(&self, req: &RecoverRequest<'_>) -> DbResult<RecoverReport> {
        self.recover_journal_inner(req, None, false)
    }

    fn recover_journal_inner(
        &self,
        req: &RecoverRequest<'_>,
        before_apply_entry: Option<&dyn Fn(i64)>,
        force_missing_file_identity: bool,
    ) -> DbResult<RecoverReport> {
        let consistency = self.verify_journal_pending_consistency()?;
        let reference_mismatches = collect_reference_mismatches(self)?;

        let inconsistent_ids: BTreeSet<i64> = consistency
            .only_in_history
            .iter()
            .chain(consistency.only_in_pending.iter())
            .copied()
            .collect();
        let mismatch_ids: BTreeSet<i64> =
            reference_mismatches.iter().map(|m| m.journal_id).collect();

        let open_rows = self.list_journal_entries(&JournalFilter {
            op_type: None,
            state: None,
            incomplete_only: true,
            limit: req.limit,
        })?;

        let mut entries = Vec::with_capacity(open_rows.len());
        let mut retained_artifacts = Vec::new();
        let tmp_removed_count = 0usize;

        for row in &open_rows {
            // Collect any uncleaned_tmp markers recorded on this journal entry (never deleted blindly).
            if let Some(err_msg) = row.error_message.as_deref() {
                for marker in extract_uncleaned_tmp_markers(err_msg) {
                    retained_artifacts.push(RetainedArtifact {
                        journal_id: Some(row.id),
                        storage_id: row.dst_storage_id.clone(),
                        path: marker,
                        reason: "recorded uncleaned_tmp marker in journal_history; ownership cannot be re-verified without original open handle (preserved)".to_string(),
                    });
                }
            }

            // NEVER hide consistency or reference mismatches by forcing terminal states.
            if inconsistent_ids.contains(&row.id) || mismatch_ids.contains(&row.id) {
                entries.push(RecoverEntryReport {
                    journal_id: row.id,
                    op_type: row.op_type.clone(),
                    previous_state: row.state.clone(),
                    resulting_state: row.state.clone(),
                    action: RecoverAction::Held,
                    src_observation: None,
                    dst_observation: None,
                    reason: "journal_history/journal_pending consistency or reference mismatch; holding without forcing terminal transition".to_string(),
                });
                continue;
            }

            let (src_obs, src_root, dst_obs, dst_root) =
                observe_entry_endpoints(self, req.host_id, req.identity_req, row, req.dry_run);

            let decision = plan_entry_recovery(
                self,
                row,
                src_obs.as_ref(),
                src_root.as_deref(),
                dst_obs.as_ref(),
                dst_root.as_deref(),
            )?;

            if let Some(hook) = before_apply_entry {
                hook(row.id);
            }

            let (action, resulting_state, reason) = match decision {
                PlannedDecision::Hold { reason } => {
                    (RecoverAction::Held, row.state.clone(), reason)
                }
                PlannedDecision::RollBack { reason } if req.dry_run => (
                    RecoverAction::RolledBack,
                    "rolled_back".to_string(),
                    format!("[dry-run] {reason}"),
                ),
                PlannedDecision::RollBack { reason } => apply_terminal_transition(
                    self,
                    req.host_id,
                    req.identity_req,
                    row,
                    JournalState::RolledBack,
                    RecoverAction::RolledBack,
                    &reason,
                )?,
                PlannedDecision::ResolveSuperseded { reason } if req.dry_run => (
                    RecoverAction::ResolvedSuperseded,
                    "resolved".to_string(),
                    format!("[dry-run] {reason}"),
                ),
                PlannedDecision::ResolveSuperseded { reason } => apply_terminal_transition(
                    self,
                    req.host_id,
                    req.identity_req,
                    row,
                    JournalState::Resolved,
                    RecoverAction::ResolvedSuperseded,
                    &reason,
                )?,
                PlannedDecision::FinalizeMoveCommit if req.dry_run => {
                    match check_move_commit_preconditions(&self.conn, row, dst_root.as_deref())? {
                        Ok(_) => (
                            RecoverAction::FinalizedCommitted,
                            "committed".to_string(),
                            "[dry-run] would finalize verified move after source removal"
                                .to_string(),
                        ),
                        Err(reason) => (
                            RecoverAction::Held,
                            row.state.clone(),
                            format!("[dry-run] {reason}"),
                        ),
                    }
                }
                PlannedDecision::FinalizeMoveCommit => {
                    apply_finalize_move_commit(self, req.host_id, req.identity_req, row)?
                }
                PlannedDecision::FinalizeCopyCommit if req.dry_run => {
                    let Some(EntityObservation::Matched { actual_hash, .. }) = dst_obs.as_ref()
                    else {
                        return Err(DbError::InvalidInput(
                            "internal error: FinalizeCopyCommit without matched dst".into(),
                        ));
                    };
                    match check_copy_commit_preconditions(
                        &self.conn,
                        row,
                        actual_hash,
                        dst_root.as_deref(),
                    )? {
                        Ok(_) => (
                            RecoverAction::FinalizedCommitted,
                            "committed".to_string(),
                            format!(
                                "[dry-run] would finalize verified {} into catalog",
                                row.op_type
                            ),
                        ),
                        Err(reason) => (
                            RecoverAction::Held,
                            row.state.clone(),
                            format!("[dry-run] {reason}"),
                        ),
                    }
                }
                PlannedDecision::FinalizeCopyCommit => {
                    apply_finalize_copy_commit(self, req.host_id, req.identity_req, row)?
                }
            };

            entries.push(RecoverEntryReport {
                journal_id: row.id,
                op_type: row.op_type.clone(),
                previous_state: row.state.clone(),
                resulting_state,
                action,
                src_observation: src_obs,
                dst_observation: dst_obs,
                reason,
            });
        }

        // Inspect explicit owned-tmp candidates. Because `#![forbid(unsafe_code)]` prohibits
        // OS-level handle-pinned atomic unlink (e.g. Win32 SetFileInformationByHandle),
        // `recover_journal` NEVER deletes files by path here; it validates filename/catalog/
        // mount/identity and ALWAYS preserves and reports every candidate for safe review.
        for cand in req.cleanup_candidates {
            if let Err(e) = validate_safe_rel_path(&cand.rel_path) {
                retained_artifacts.push(RetainedArtifact {
                    journal_id: cand.journal_id,
                    storage_id: Some(cand.storage_id.clone()),
                    path: cand.rel_path.clone(),
                    reason: format!("unsafe rel_path; preserved ({e})"),
                });
                continue;
            }
            let file_name = cand.rel_path.rsplit('/').next().unwrap_or("");
            let is_known_tmp_name = parse_tmp_filename(file_name).is_some()
                || wing_photovault_core::copy::parse_wingpv_copy_tmp_filename(file_name).is_some();
            if !is_known_tmp_name {
                retained_artifacts.push(RetainedArtifact {
                    journal_id: cand.journal_id,
                    storage_id: Some(cand.storage_id.clone()),
                    path: cand.rel_path.clone(),
                    reason: "not a recognized WING PhotoVault temporary filename; preserved".to_string(),
                });
                continue;
            }
            if let Some(sk) = self.resolve_storage_key(&cand.storage_id)? {
                let in_files: bool = self.conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM files WHERE storage_key = ?1 AND rel_path = ?2)",
                    params![sk, cand.rel_path],
                    |r| r.get(0),
                )?;
                let in_retained =
                    ensure_path_not_reserved_by_retained(&self.conn, sk, &cand.storage_id, &cand.rel_path)
                        .is_err();
                if in_files || in_retained {
                    retained_artifacts.push(RetainedArtifact {
                        journal_id: cand.journal_id,
                        storage_id: Some(cand.storage_id.clone()),
                        path: cand.rel_path.clone(),
                        reason: "path is protected by catalog (files or retained); preserved".to_string(),
                    });
                    continue;
                }
            }
            let assess = match self.verify_live_for_operation(
                &cand.storage_id,
                req.host_id,
                StoragePolicy::ReadSource,
                req.identity_req,
                false,
                req.dry_run,
            ) {
                Ok(a) => a,
                Err(e) => {
                    retained_artifacts.push(RetainedArtifact {
                        journal_id: cand.journal_id,
                        storage_id: Some(cand.storage_id.clone()),
                        path: cand.rel_path.clone(),
                        reason: format!("storage/volume identity verification failed; preserved ({e})"),
                    });
                    continue;
                }
            };
            let Some(root) = assess.root_path else {
                retained_artifacts.push(RetainedArtifact {
                    journal_id: cand.journal_id,
                    storage_id: Some(cand.storage_id.clone()),
                    path: cand.rel_path.clone(),
                    reason: "missing mount root; preserved".to_string(),
                });
                continue;
            };
            let full = root.join(cand.rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
            if let Err(e) = ensure_path_contained_in_root(&root, &cand.rel_path, true) {
                retained_artifacts.push(RetainedArtifact {
                    journal_id: cand.journal_id,
                    storage_id: Some(cand.storage_id.clone()),
                    path: full.display().to_string(),
                    reason: format!("path containment check failed; preserved ({e})"),
                });
                continue;
            }
            let Some(expected_id) = cand.expected_identity.as_ref() else {
                retained_artifacts.push(RetainedArtifact {
                    journal_id: cand.journal_id,
                    storage_id: Some(cand.storage_id.clone()),
                    path: full.display().to_string(),
                    reason: "expected file identity unavailable; cannot prove ownership (preserved)".to_string(),
                });
                continue;
            };
            let actual_id = if force_missing_file_identity {
                None
            } else {
                match FileIdentity::from_regular_non_reparse_path(&full) {
                    Ok(id) => id,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => {
                        retained_artifacts.push(RetainedArtifact {
                            journal_id: cand.journal_id,
                            storage_id: Some(cand.storage_id.clone()),
                            path: full.display().to_string(),
                            reason: format!("failed to inspect file identity; preserved ({e})"),
                        });
                        continue;
                    }
                }
            };
            if actual_id.as_ref() != Some(expected_id) {
                retained_artifacts.push(RetainedArtifact {
                    journal_id: cand.journal_id,
                    storage_id: Some(cand.storage_id.clone()),
                    path: full.display().to_string(),
                    reason: "file identity mismatch or unavailable (possible tmp-name reuse); preserved".to_string(),
                });
                continue;
            }
            retained_artifacts.push(RetainedArtifact {
                journal_id: cand.journal_id,
                storage_id: Some(cand.storage_id.clone()),
                path: full.display().to_string(),
                reason: "identity verified, but atomic handle-pinned unlink is unavailable in safe Rust (#![forbid(unsafe_code)]); preserved for review".to_string(),
            });
        }

        // Report discovered stray `.wingpv-tmp-{journal_id}-{uuid}` and legacy
        // `.wingpv-copy-{pid}-{seq}.tmp` files without blindly deleting them.
        if req.scan_tmp_files {
            for cfg in self.list_storage_configs()? {
                let Ok(assess) = self.verify_live_for_operation(
                    &cfg.id,
                    req.host_id,
                    StoragePolicy::ReadSource,
                    req.identity_req,
                    false,
                    req.dry_run,
                ) else {
                    continue;
                };
                if let Some(root) = assess.root_path {
                    for (jid, path) in find_tmp_files(&root) {
                        retained_artifacts.push(RetainedArtifact {
                            journal_id: jid,
                            storage_id: Some(cfg.id.clone()),
                            path: path.display().to_string(),
                            reason: "discovered leftover temporary file (.wingpv-tmp-*); preserved for review".to_string(),
                        });
                    }
                    for stray in find_wingpv_copy_tmp_files(&root) {
                        retained_artifacts.push(RetainedArtifact {
                            journal_id: None,
                            storage_id: Some(cfg.id.clone()),
                            path: stray.path.display().to_string(),
                            reason: "discovered leftover legacy temporary file (.wingpv-copy-*); preserved for review".to_string(),
                        });
                    }
                }
            }
        }

        // Also surface `uncleaned_tmp` markers from `failed` entries so operators see them.
        let failed_rows = self.list_journal_entries(&JournalFilter {
            op_type: None,
            state: Some("failed".to_string()),
            incomplete_only: false,
            limit: req.limit,
        })?;
        for row in &failed_rows {
            if let Some(err_msg) = row.error_message.as_deref() {
                for marker in extract_uncleaned_tmp_markers(err_msg) {
                    retained_artifacts.push(RetainedArtifact {
                        journal_id: Some(row.id),
                        storage_id: row.dst_storage_id.clone(),
                        path: marker,
                        reason: "recorded uncleaned_tmp marker on failed journal entry; preserved for review".to_string(),
                    });
                }
            }
        }

        let readiness_after = self.check_journal_health()?;
        Ok(RecoverReport {
            dry_run: req.dry_run,
            consistency,
            reference_mismatches,
            entries,
            retained_artifacts,
            tmp_removed_count,
            readiness_after,
        })
    }
}

#[cfg(test)]
mod tests;
