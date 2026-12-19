//! D10b: Catalog interrupted-operation recovery (`recover_journal`) and migration
//! readiness gate (`check_migration_readiness`).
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
use crate::repo::{FileIdentity, CatalogStore};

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

/// Request parameters for `CatalogStore::recover_journal`.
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
    pub readiness_after: MigrationReadinessReport,
}

/// Shared readiness gate contract consumed by `wingpv-migrate` (#73) and D11b (#74).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MigrationReadinessReport {
    pub ready: bool,
    pub open_journal_count: usize,
    pub pending_journal_count: usize,
    pub failed_journal_count: usize,
    pub consistency: JournalConsistencyReport,
    pub reference_mismatches: Vec<JournalReferenceMismatch>,
    pub blocking_reasons: Vec<String>,
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct RecoverTestHooks<'a> {
    pub before_apply_entry: Option<&'a dyn Fn(i64)>,
    pub force_missing_file_identity: bool,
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

fn collect_reference_mismatches(db: &CatalogStore) -> DbResult<Vec<JournalReferenceMismatch>> {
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
    db: &CatalogStore,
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
    db: &CatalogStore,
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
    db: &CatalogStore,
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

fn dst_has_retained_row(db: &CatalogStore, dst_storage_id: &str, dst_rel_path: &str) -> DbResult<bool> {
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
    db: &CatalogStore,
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
    db: &CatalogStore,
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
    db: &CatalogStore,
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
    db: &CatalogStore,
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
    db: &CatalogStore,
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

impl CatalogStore {
    /// Evaluate whether this catalog has a clean, consistent journal suitable for
    /// migration/cutover handoff (#73 / #74).
    ///
    /// - `ready` is `true` ONLY when there are 0 open operations, 0 pending rows,
    ///   0 consistency discrepancies, and 0 history/pending reference mismatches.
    /// - `failed_journal_count` is reported separately for operator review and does NOT
    ///   get automatically cleared or resumed.
    pub fn check_migration_readiness(&self) -> DbResult<MigrationReadinessReport> {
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
        Ok(MigrationReadinessReport {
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
        #[cfg(test)]
        {
            self.recover_journal_with_hook(req, &RecoverTestHooks::default())
        }
        #[cfg(not(test))]
        {
            self.recover_journal_inner(req, None, false)
        }
    }

    #[cfg(test)]
    pub(crate) fn recover_journal_with_hook(
        &self,
        req: &RecoverRequest<'_>,
        hooks: &RecoverTestHooks<'_>,
    ) -> DbResult<RecoverReport> {
        self.recover_journal_inner(
            req,
            hooks.before_apply_entry,
            hooks.force_missing_file_identity,
        )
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

        let readiness_after = self.check_migration_readiness()?;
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
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::Path;
    use wing_photovault_core::config::StorageConfig;
    use wing_photovault_core::model::{AccessMode, BackupMode, MediaType, StorageTier};
    use wing_photovault_core::volume::VOLUME_ID_FILENAME;

    fn write_volume_id_marker(root: &Path, volume_id: &str) -> std::io::Result<()> {
        fs::write(root.join(VOLUME_ID_FILENAME), format!("{volume_id}\n"))
    }

    fn mk_storage(id: &str, root: PathBuf, tier: StorageTier, volume_id: &str) -> StorageConfig {
        StorageConfig {
            id: id.to_string(),
            root,
            media: MediaType::Nvme,
            tier,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some(format!("dom-{id}")),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: Some(volume_id.to_string()),
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        }
    }

    fn seed_env() -> (tempfile::TempDir, CatalogStore, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("catalog.db");
        let db = CatalogStore::create_new(&db_path).unwrap();
        db.upsert_host("h1", "MainPC", "windows").unwrap();

        let src_root = dir.path().join("src_hot");
        let dst_root = dir.path().join("dst_archive");
        fs::create_dir_all(&src_root).unwrap();
        fs::create_dir_all(&dst_root).unwrap();
        write_volume_id_marker(&src_root, "VOL-SRC").unwrap();
        write_volume_id_marker(&dst_root, "VOL-DST").unwrap();

        let src_cfg = mk_storage("hot", src_root.clone(), StorageTier::Hot, "VOL-SRC");
        db.upsert_storage_config(&src_cfg, false).unwrap();
        db.upsert_storage_mount("hot", "h1", &src_root).unwrap();

        let dst_cfg = mk_storage("archive", dst_root.clone(), StorageTier::Archive, "VOL-DST");
        db.upsert_storage_config(&dst_cfg, false).unwrap();
        db.upsert_storage_mount("archive", "h1", &dst_root).unwrap();

        (dir, db, src_root, dst_root)
    }

    fn seed_file_record(
        db: &CatalogStore,
        storage_id: &str,
        rel_path: &str,
        bytes: &[u8],
    ) -> (i64, i64, i64, String) {
        let hash = blake3::hash(bytes).to_hex().to_string();
        let sk = db.resolve_storage_key(storage_id).unwrap().unwrap();
        let now = 1_700_000_000_000_000_000i64;
        db.conn()
            .execute(
                "INSERT INTO contents (hash_algo, hash_hex, byte_size, media_kind, format, created_at)
                 VALUES ('blake3', ?1, ?2, 'photo', 'jpeg', ?3)",
                params![hash, bytes.len() as i64, now],
            )
            .unwrap();
        let cid = db.conn().last_insert_rowid();
        db.conn()
            .execute(
                "INSERT INTO assets (created_at, updated_at, public_id) VALUES (?1, ?1, ?2)",
                params![now, format!("pub-{cid}")],
            )
            .unwrap();
        let aid = db.conn().last_insert_rowid();
        db.conn()
            .execute(
                "INSERT INTO asset_contents (asset_id, content_id) VALUES (?1, ?2)",
                params![aid, cid],
            )
            .unwrap();
        let (fname, fstem, ext) = split_rel_path_parts(rel_path);
        db.conn()
            .execute(
                "INSERT INTO files (storage_key, rel_path, file_name, file_stem, ext, byte_size, mtime_ns, content_id, asset_id, role, presence, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'original', 'present', ?7, ?7)",
                params![sk, rel_path, fname, fstem, ext, bytes.len() as i64, now, cid, aid],
            )
            .unwrap();
        let fid = db.conn().last_insert_rowid();
        (aid, cid, fid, hash)
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_open_journal(
        db: &CatalogStore,
        op_type: JournalOpType,
        state: JournalState,
        aid: Option<i64>,
        fid: Option<i64>,
        src: Option<(&str, &str)>,
        dst: Option<(&str, &str)>,
        hash: &str,
        size: i64,
    ) -> i64 {
        let input = crate::model::JournalEntryInput {
            op_group_id: "grp-test".to_string(),
            op_type,
            state,
            host_id: Some("h1".to_string()),
            asset_id: aid,
            file_id: fid,
            src_storage_id: src.map(|(s, _)| s.to_string()),
            src_rel_path: src.map(|(_, p)| p.to_string()),
            dst_storage_id: dst.map(|(s, _)| s.to_string()),
            dst_rel_path: dst.map(|(_, p)| p.to_string()),
            expected_algo: Some("blake3".to_string()),
            expected_hash: Some(hash.to_string()),
            actual_hash: (state == JournalState::Verified).then(|| hash.to_string()),
            byte_size: Some(size),
            error_message: None,
        };
        db.insert_journal_entry(&input).unwrap()
    }

    #[test]
    fn d10b_move_verified_after_source_removal_finalizes_and_is_idempotent() {
        let (dir, db, _src_root, dst_root) = seed_env();
        let data = b"MOVE-VERIFIED-PAYLOAD";
        let (aid, _cid, fid, hash) = seed_file_record(&db, "hot", "a.jpg", data);

        // Simulate abrupt crash right after source removal and before DB commit:
        // src file is gone, dst file is written and verified, journal stays `verified` + pending.
        fs::write(dst_root.join("a.jpg"), data).unwrap();
        let jid = insert_open_journal(
            &db,
            JournalOpType::Move,
            JournalState::Verified,
            Some(aid),
            Some(fid),
            Some(("hot", "a.jpg")),
            Some(("archive", "a.jpg")),
            &hash,
            data.len() as i64,
        );
        drop(db);

        // Reopen DB (simulating fresh process after crash without cleanup).
        let db2 = CatalogStore::open(&dir.path().join("catalog.db")).unwrap();
        assert!(!db2.check_migration_readiness().unwrap().ready);

        // dry-run must NOT mutate DB or mount_probe.
        let mut dry_req = RecoverRequest::new("h1");
        dry_req.dry_run = true;
        dry_req.identity_req = IdentityRequirement::RequireVerified;
        let dry_rep = db2.recover_journal(&dry_req).unwrap();
        assert_eq!(dry_rep.entries.len(), 1);
        assert_eq!(dry_rep.entries[0].action, RecoverAction::FinalizedCommitted);
        assert!(!dry_rep.readiness_after.ready);
        let probe_cnt: i64 = db2
            .conn()
            .query_row("SELECT COUNT(*) FROM mount_probe", [], |r| r.get(0))
            .unwrap();
        assert_eq!(probe_cnt, 0);

        // Actual recover finalizes move atomically, preserving file ID and Asset ID.
        let mut req = RecoverRequest::new("h1");
        req.dry_run = false;
        req.identity_req = IdentityRequirement::RequireVerified;
        let rep = db2.recover_journal(&req).unwrap();
        assert_eq!(rep.entries[0].journal_id, jid);
        assert_eq!(rep.entries[0].action, RecoverAction::FinalizedCommitted);
        assert!(rep.readiness_after.ready);
        assert_eq!(db2.count_pending_journal().unwrap(), 0);

        let (st_id, rel, got_aid): (String, String, i64) = db2
            .conn()
            .query_row(
                "SELECT sc.id, f.rel_path, f.asset_id FROM files f JOIN storage_config sc ON sc.storage_key = f.storage_key WHERE f.id = ?1",
                params![fid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((st_id.as_str(), rel.as_str(), got_aid), ("archive", "a.jpg", aid));

        // Second recover is strictly idempotent (0 open entries, still ready).
        let rep2 = db2.recover_journal(&req).unwrap();
        assert!(rep2.entries.is_empty());
        assert!(rep2.readiness_after.ready);
    }

    #[test]
    fn d10b_decision_matrix_holds_both_present_both_missing_diff_content_and_offline() {
        let (_dir, db, src_root, dst_root) = seed_env();
        let d1 = b"SAME-SIZE-CASE-1";
        let d2 = b"SAME-SIZE-CASE-2";
        let d3 = b"SAME-SIZE-CASE-3";
        let d4 = b"SAME-SIZE-CASE-4";
        let diff = b"DIFF-SIZE-654321"; // exact same byte length (16 bytes) -> must hash, not trust size!

        // 1. Both src and dst present (Move) -> HELD (never delete original!)
        let (a1, _, f1, h1) = seed_file_record(&db, "hot", "both.jpg", d1);
        fs::write(src_root.join("both.jpg"), d1).unwrap();
        fs::write(dst_root.join("both.jpg"), d1).unwrap();
        let j1 = insert_open_journal(
            &db,
            JournalOpType::Move,
            JournalState::Verified,
            Some(a1),
            Some(f1),
            Some(("hot", "both.jpg")),
            Some(("archive", "both.jpg")),
            &h1,
            d1.len() as i64,
        );

        // 2. Both missing (Move) -> HELD
        let (a2, _, f2, h2) = seed_file_record(&db, "hot", "none.jpg", d2);
        let j2 = insert_open_journal(
            &db,
            JournalOpType::Move,
            JournalState::Verified,
            Some(a2),
            Some(f2),
            Some(("hot", "none.jpg")),
            Some(("archive", "none.jpg")),
            &h2,
            d2.len() as i64,
        );

        // 3. Same size, DIFFERENT content at dst (Backup) -> HELD (hash mismatch caught!)
        let (a3, _, f3, h3) = seed_file_record(&db, "hot", "diff.jpg", d3);
        fs::write(src_root.join("diff.jpg"), d3).unwrap();
        fs::write(dst_root.join("diff.jpg"), diff).unwrap();
        let j3 = insert_open_journal(
            &db,
            JournalOpType::Backup,
            JournalState::Verified,
            Some(a3),
            Some(f3),
            Some(("hot", "diff.jpg")),
            Some(("archive", "diff.jpg")),
            &h3,
            d3.len() as i64,
        );

        // 4. Src only, dst missing (Move planned) -> ROLLED BACK
        let (a4, _, f4, h4) = seed_file_record(&db, "hot", "src_only.jpg", d4);
        fs::write(src_root.join("src_only.jpg"), d4).unwrap();
        let j4 = insert_open_journal(
            &db,
            JournalOpType::Move,
            JournalState::Planned,
            Some(a4),
            Some(f4),
            Some(("hot", "src_only.jpg")),
            Some(("archive", "src_only.jpg")),
            &h4,
            d4.len() as i64,
        );

        let mut req = RecoverRequest::new("h1");
        req.dry_run = false;
        let rep = db.recover_journal(&req).unwrap();

        let action_of = |id: i64| rep.entries.iter().find(|e| e.journal_id == id).unwrap().action;
        assert_eq!(action_of(j1), RecoverAction::Held);
        assert_eq!(action_of(j2), RecoverAction::Held);
        assert_eq!(action_of(j3), RecoverAction::Held);
        assert_eq!(action_of(j4), RecoverAction::RolledBack);

        // Original and differing dst files are strictly untouched.
        assert!(src_root.join("both.jpg").exists());
        assert_eq!(fs::read(dst_root.join("diff.jpg")).unwrap(), diff);
        assert!(!rep.readiness_after.ready);
    }

    #[test]
    fn d10b_offline_storage_and_mount_change_hold_without_marking_missing() {
        let (_dir, db, src_root, dst_root) = seed_env();
        let data = b"OFFLINE-CHECK";
        let (aid, _, fid, hash) = seed_file_record(&db, "hot", "off.jpg", data);
        fs::write(src_root.join("off.jpg"), data).unwrap();
        let jid = insert_open_journal(
            &db,
            JournalOpType::Backup,
            JournalState::Planned,
            Some(aid),
            Some(fid),
            Some(("hot", "off.jpg")),
            Some(("archive", "off.jpg")),
            &hash,
            data.len() as i64,
        );

        // Swap volume marker on dst_root to simulate wrong volume / mount change!
        write_volume_id_marker(&dst_root, "VOL-WRONG").unwrap();

        let mut req = RecoverRequest::new("h1");
        req.dry_run = false;
        req.identity_req = IdentityRequirement::RequireVerified;
        let rep = db.recover_journal(&req).unwrap();
        assert_eq!(rep.entries[0].journal_id, jid);
        assert_eq!(rep.entries[0].action, RecoverAction::Held);

        // files.presence MUST remain 'present' (offline/mismatch != missing).
        let presence: String = db
            .conn()
            .query_row("SELECT presence FROM files WHERE id = ?1", params![fid], |r| r.get(0))
            .unwrap();
        assert_eq!(presence, "present");
    }

    #[test]
    fn d10b_consistency_and_reference_mismatch_are_held_never_hidden_and_failed_not_resumed() {
        let (_dir, db, src_root, _dst_root) = seed_env();
        let data = b"CONSISTENCY-DATA";
        let (aid, _, fid, hash) = seed_file_record(&db, "hot", "c.jpg", data);
        fs::write(src_root.join("c.jpg"), data).unwrap();

        // 1. Open history entry with missing journal_pending (only_in_history)
        let j_missing_pend = insert_open_journal(
            &db,
            JournalOpType::Backup,
            JournalState::Planned,
            Some(aid),
            Some(fid),
            Some(("hot", "c.jpg")),
            Some(("archive", "c.jpg")),
            &hash,
            data.len() as i64,
        );
        db.conn()
            .execute("DELETE FROM journal_pending WHERE id = ?1", params![j_missing_pend])
            .unwrap();

        // 2. Open history entry with mismatched journal_pending.asset_id
        let j_ref_mismatch = insert_open_journal(
            &db,
            JournalOpType::Backup,
            JournalState::Planned,
            Some(aid),
            Some(fid),
            Some(("hot", "c.jpg")),
            Some(("archive", "c2.jpg")),
            &hash,
            data.len() as i64,
        );
        db.conn()
            .execute(
                "UPDATE journal_pending SET asset_id = NULL WHERE id = ?1",
                params![j_ref_mismatch],
            )
            .unwrap();

        // 3. Failed entry (must remain 'failed' and never be resumed)
        let j_failed = insert_open_journal(
            &db,
            JournalOpType::Backup,
            JournalState::Failed,
            Some(aid),
            Some(fid),
            Some(("hot", "c.jpg")),
            Some(("archive", "c3.jpg")),
            &hash,
            data.len() as i64,
        );

        let mut req = RecoverRequest::new("h1");
        req.dry_run = false;
        let rep = db.recover_journal(&req).unwrap();

        assert!(rep.consistency.only_in_history.contains(&j_missing_pend));
        assert!(rep.reference_mismatches.iter().any(|m| m.journal_id == j_ref_mismatch && m.field == "asset_id"));
        assert_eq!(
            rep.entries.iter().find(|e| e.journal_id == j_missing_pend).unwrap().action,
            RecoverAction::Held
        );
        assert_eq!(
            rep.entries.iter().find(|e| e.journal_id == j_ref_mismatch).unwrap().action,
            RecoverAction::Held
        );
        assert!(!rep.readiness_after.ready);
        assert_eq!(rep.readiness_after.failed_journal_count, 1);

        // Neither inconsistent entry was forced terminal, and failed entry stayed failed.
        assert_eq!(db.get_journal_entry(j_missing_pend).unwrap().unwrap().state, "planned");
        assert_eq!(db.get_journal_entry(j_ref_mismatch).unwrap().unwrap().state, "planned");
        assert_eq!(db.get_journal_entry(j_failed).unwrap().unwrap().state, "failed");
    }

    #[test]
    fn d10b_concurrent_finalization_between_plan_and_apply_is_skipped_cleanly() {
        let (dir, db, src_root, _dst_root) = seed_env();
        let data = b"CONCURRENT-DATA";
        let (aid, _, fid, hash) = seed_file_record(&db, "hot", "race.jpg", data);
        fs::write(src_root.join("race.jpg"), data).unwrap();
        let jid = insert_open_journal(
            &db,
            JournalOpType::Backup,
            JournalState::Planned,
            Some(aid),
            Some(fid),
            Some(("hot", "race.jpg")),
            Some(("archive", "race.jpg")),
            &hash,
            data.len() as i64,
        );

        let db_path = dir.path().join("catalog.db");
        let hook = |entry_id: i64| {
            let other = CatalogStore::open(&db_path).unwrap();
            other
                .update_journal_state(entry_id, JournalState::Failed, None, Some("concurrently finalized"))
                .unwrap();
        };
        let hooks = RecoverTestHooks {
            before_apply_entry: Some(&hook),
            force_missing_file_identity: false,
        };

        let mut req = RecoverRequest::new("h1");
        req.dry_run = false;
        let rep = db.recover_journal_with_hook(&req, &hooks).unwrap();
        assert_eq!(rep.entries[0].journal_id, jid);
        assert_eq!(rep.entries[0].action, RecoverAction::SkippedAlreadyChanged);
        assert_eq!(rep.entries[0].resulting_state, "failed");
        assert_eq!(db.get_journal_entry(jid).unwrap().unwrap().state, "failed");
    }

    #[test]
    fn d10b_artifacts_preserve_reused_tmp_swapped_volume_and_missing_identity() {
        let (_dir, db, _src_root, dst_root) = seed_env();

        // 1. Reused tmp name (create tmp, record identity, replace with new file of same name)
        let reused_path = dst_root.join(".reused.tmp");
        let orig_cand = {
            let mut f = fs::File::create(&reused_path).unwrap();
            f.write_all(b"orig").unwrap();
            OwnedTmpCandidate::from_open_file(Some(10), "archive", ".reused.tmp", &f)
        };
        fs::remove_file(&reused_path).unwrap();
        fs::write(&reused_path, b"UNRELATED-NEW-FILE").unwrap();

        // 2. Unverified candidate (missing identity)
        let unverified_path = dst_root.join(".unverified.tmp");
        fs::write(&unverified_path, b"KEEP-UNVERIFIED").unwrap();
        let unverified_cand = OwnedTmpCandidate::unverified(Some(11), "archive", ".unverified.tmp");

        // 3. Valid owned tmp candidate (identity verified, still preserved because atomic
        //    handle-pinned unlink is unavailable in safe Rust)
        let valid_path = dst_root.join(".wingpv-tmp-12-00000000-0000-7000-8000-000000000012");
        let valid_cand = {
            let mut f = fs::File::create(&valid_path).unwrap();
            f.write_all(b"owned-tmp").unwrap();
            OwnedTmpCandidate::from_open_file(
                Some(12),
                "archive",
                ".wingpv-tmp-12-00000000-0000-7000-8000-000000000012",
                &f,
            )
        };

        let candidates = [orig_cand, unverified_cand, valid_cand];
        let mut req = RecoverRequest::new("h1");
        req.dry_run = false;
        req.scan_tmp_files = false;
        req.identity_req = IdentityRequirement::RequireVerified;
        req.cleanup_candidates = &candidates;

        let rep = db.recover_journal(&req).unwrap();
        assert_eq!(rep.tmp_removed_count, 0);
        assert_eq!(fs::read(&valid_path).unwrap(), b"owned-tmp");
        assert_eq!(fs::read(&reused_path).unwrap(), b"UNRELATED-NEW-FILE");
        assert_eq!(fs::read(&unverified_path).unwrap(), b"KEEP-UNVERIFIED");
        assert!(rep.retained_artifacts.iter().any(|a| a.journal_id == Some(10)));
        assert!(rep.retained_artifacts.iter().any(|a| a.journal_id == Some(11)));
        assert!(rep.retained_artifacts.iter().any(|a| a.journal_id == Some(12)));

        // 4. Forced missing FileIdentity preserves file cleanly without panic
        let no_id_path = dst_root.join(".noid.tmp");
        let no_id_cand = {
            let mut f = fs::File::create(&no_id_path).unwrap();
            f.write_all(b"keep-noid").unwrap();
            OwnedTmpCandidate::from_open_file(Some(13), "archive", ".noid.tmp", &f)
        };
        let cands2 = [no_id_cand];
        req.cleanup_candidates = &cands2;
        let hooks = RecoverTestHooks {
            before_apply_entry: None,
            force_missing_file_identity: true,
        };
        let rep2 = db.recover_journal_with_hook(&req, &hooks).unwrap();
        assert_eq!(rep2.tmp_removed_count, 0);
        assert_eq!(fs::read(&no_id_path).unwrap(), b"keep-noid");
        assert!(rep2.retained_artifacts.iter().any(|a| a.journal_id == Some(13)));
    }

    #[test]
    fn d10b_backup_verified_finalizes_and_superseded_resolves_without_resolving_diff_content_failed() {
        let (_dir, db, src_root, dst_root) = seed_env();
        let data = b"BACKUP-CONTENT-A";
        let other_hash = blake3::hash(b"DIFFERENT-CONTENT-B").to_hex().to_string();
        let (aid, _, fid, hash) = seed_file_record(&db, "hot", "b.jpg", data);
        fs::write(src_root.join("b.jpg"), data).unwrap();
        fs::write(dst_root.join("b.jpg"), data).unwrap();

        // Prior failed backup at the SAME dst with DIFFERENT content hash -> MUST stay failed!
        let j_diff_failed = insert_open_journal(
            &db,
            JournalOpType::Backup,
            JournalState::Failed,
            Some(aid),
            Some(fid),
            Some(("hot", "b.jpg")),
            Some(("archive", "b.jpg")),
            &other_hash,
            data.len() as i64,
        );

        // Verified backup ready to finalize
        let j_ver = insert_open_journal(
            &db,
            JournalOpType::Backup,
            JournalState::Verified,
            Some(aid),
            Some(fid),
            Some(("hot", "b.jpg")),
            Some(("archive", "b.jpg")),
            &hash,
            data.len() as i64,
        );

        let mut req = RecoverRequest::new("h1");
        req.dry_run = false;
        let rep = db.recover_journal(&req).unwrap();
        assert_eq!(rep.entries.len(), 1);
        assert_eq!(rep.entries[0].journal_id, j_ver);
        assert_eq!(rep.entries[0].action, RecoverAction::FinalizedCommitted);
        // Recovered backup MUST be registered with role='backup' (not 'original').
        let dst_role: String = db
            .conn()
            .query_row(
                "SELECT f.role FROM files f JOIN storage_config sc ON sc.storage_key = f.storage_key WHERE sc.id = 'archive' AND f.rel_path = 'b.jpg'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(dst_role, "backup");
        // Different-content failed entry at same destination MUST remain 'failed'.
        assert_eq!(db.get_journal_entry(j_diff_failed).unwrap().unwrap().state, "failed");

        // Now a second planned backup for the exact same already-present file -> ResolvedSuperseded
        let j_dup = insert_open_journal(
            &db,
            JournalOpType::Backup,
            JournalState::Planned,
            Some(aid),
            Some(fid),
            Some(("hot", "b.jpg")),
            Some(("archive", "b.jpg")),
            &hash,
            data.len() as i64,
        );
        let rep2 = db.recover_journal(&req).unwrap();
        assert_eq!(rep2.entries.len(), 1);
        assert_eq!(rep2.entries[0].journal_id, j_dup);
        assert_eq!(rep2.entries[0].action, RecoverAction::ResolvedSuperseded);
        assert!(rep2.readiness_after.ready);
    }

    #[test]
    fn d10b_retention_planned_rolls_back_and_verified_holds_for_review() {
        let (_dir, db, src_root, _dst_root) = seed_env();
        let data = b"RETENTION-DATA";
        let (aid, _, fid, hash) = seed_file_record(&db, "hot", "r.jpg", data);
        fs::write(src_root.join("r.jpg"), data).unwrap();

        let j_planned = insert_open_journal(
            &db,
            JournalOpType::TrashPut,
            JournalState::Planned,
            Some(aid),
            Some(fid),
            Some(("hot", "r.jpg")),
            Some(("hot", ".wing-photovault-trash/r.jpg")),
            &hash,
            data.len() as i64,
        );
        let j_verified = insert_open_journal(
            &db,
            JournalOpType::TrashDelete,
            JournalState::Verified,
            Some(aid),
            Some(fid),
            Some(("hot", ".wing-photovault-trash/old.jpg")),
            None,
            &hash,
            data.len() as i64,
        );

        let mut req = RecoverRequest::new("h1");
        req.dry_run = false;
        let rep = db.recover_journal(&req).unwrap();
        assert_eq!(
            rep.entries.iter().find(|e| e.journal_id == j_planned).unwrap().action,
            RecoverAction::RolledBack
        );
        assert_eq!(
            rep.entries.iter().find(|e| e.journal_id == j_verified).unwrap().action,
            RecoverAction::Held
        );
        assert!(!rep.readiness_after.ready);
    }

    #[test]
    fn d10b_stray_pending_blocks_readiness_and_swapped_volume_preserves_tmp() {
        let (_dir, db, src_root, dst_root) = seed_env();
        let data = b"STRAY-PENDING";
        let (aid, _, fid, hash) = seed_file_record(&db, "hot", "s.jpg", data);
        fs::write(src_root.join("s.jpg"), data).unwrap();

        // Terminal history row with stray journal_pending row (only_in_pending)
        let j_term = insert_open_journal(
            &db,
            JournalOpType::Backup,
            JournalState::Committed,
            Some(aid),
            Some(fid),
            Some(("hot", "s.jpg")),
            Some(("archive", "s.jpg")),
            &hash,
            data.len() as i64,
        );
        db.conn()
            .execute(
                "INSERT INTO journal_pending (id, host_id, asset_id, file_id) VALUES (?1, 'h1', ?2, ?3)",
                params![j_term, aid, fid],
            )
            .unwrap();

        let readiness = db.check_migration_readiness().unwrap();
        assert!(!readiness.ready);
        assert!(readiness.consistency.only_in_pending.contains(&j_term));

        // Swapped volume marker prevents tmp cleanup
        let tmp_path = dst_root.join(".swap.tmp");
        let cand = {
            let mut f = fs::File::create(&tmp_path).unwrap();
            f.write_all(b"swap-tmp").unwrap();
            OwnedTmpCandidate::from_open_file(Some(99), "archive", ".swap.tmp", &f)
        };
        write_volume_id_marker(&dst_root, "VOL-SWAPPED").unwrap();

        let cands = [cand];
        let mut req = RecoverRequest::new("h1");
        req.dry_run = false;
        req.scan_tmp_files = false;
        req.identity_req = IdentityRequirement::RequireVerified;
        req.cleanup_candidates = &cands;
        let rep = db.recover_journal(&req).unwrap();
        assert_eq!(rep.tmp_removed_count, 0);
        assert_eq!(fs::read(&tmp_path).unwrap(), b"swap-tmp");
        assert!(rep.retained_artifacts.iter().any(|a| a.journal_id == Some(99)));
    }

    #[test]
    fn review_p1_move_holds_when_source_catalog_row_changed_to_different_content() {
        let (_dir, db, _src_root, dst_root) = seed_env();
        let data_a = b"CONTENT-A-ORIGINAL";
        let data_b = b"CONTENT-B-RESCANNED";
        let (aid_a, _, fid_a, hash_a) = seed_file_record(&db, "hot", "x.jpg", data_a);
        let (aid_b, cid_b, _, _) = seed_file_record(&db, "hot", "other_b.jpg", data_b);

        // Destination holds old content A, source is gone, journal is verified for A.
        fs::write(dst_root.join("x.jpg"), data_a).unwrap();
        let jid = insert_open_journal(
            &db,
            JournalOpType::Move,
            JournalState::Verified,
            Some(aid_a),
            Some(fid_a),
            Some(("hot", "x.jpg")),
            Some(("archive", "x.jpg")),
            &hash_a,
            data_a.len() as i64,
        );

        // Simulate rescan updating the same file_id `fid_a` to point to content B!
        db.conn()
            .execute(
                "UPDATE files SET content_id = ?1, asset_id = ?2 WHERE id = ?3",
                params![cid_b, aid_b, fid_a],
            )
            .unwrap();

        // dry-run MUST match actual run and report Held (not FinalizedCommitted).
        let mut dry_req = RecoverRequest::new("h1");
        dry_req.dry_run = true;
        let dry_rep = db.recover_journal(&dry_req).unwrap();
        assert_eq!(dry_rep.entries[0].action, RecoverAction::Held);

        let mut req = RecoverRequest::new("h1");
        req.dry_run = false;
        let rep = db.recover_journal(&req).unwrap();
        assert_eq!(rep.entries[0].journal_id, jid);
        assert_eq!(rep.entries[0].action, RecoverAction::Held);
        assert!(!rep.readiness_after.ready);
        // file_id was NOT relocated to archive.
        let st: String = db
            .conn()
            .query_row(
                "SELECT sc.id FROM files f JOIN storage_config sc ON sc.storage_key = f.storage_key WHERE f.id = ?1",
                params![fid_a],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(st, "hot");
    }

    #[test]
    fn review_p1_backup_holds_when_destination_is_reserved_by_retained() {
        let (_dir, db, src_root, dst_root) = seed_env();
        let data = b"RETAINED-COLLISION";
        let (aid, cid, fid, hash) = seed_file_record(&db, "hot", "ret.jpg", data);
        fs::write(src_root.join("ret.jpg"), data).unwrap();
        fs::write(dst_root.join("ret.jpg"), data).unwrap();

        let dst_sk = db.resolve_storage_key("archive").unwrap().unwrap();
        db.conn()
            .execute(
                "INSERT INTO retention_history (event_id, kind, legacy_id, storage, original_path, original_role, held_path, hash_algo, hash_hex, bytes, reason, entered)
                 VALUES (1, 'trash', 1, 'archive', 'ret.jpg', 'backup', 'ret.jpg', 'blake3', ?1, ?2, 'test', 1000)",
                params![hash, data.len() as i64],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO retained (event_id, storage_key, held_path, asset_id, content_id, restore_role, observation)
                 VALUES (1, ?1, 'ret.jpg', ?2, ?3, 'backup', 'present')",
                params![dst_sk, aid, cid],
            )
            .unwrap();

        let jid = insert_open_journal(
            &db,
            JournalOpType::Backup,
            JournalState::Verified,
            Some(aid),
            Some(fid),
            Some(("hot", "ret.jpg")),
            Some(("archive", "ret.jpg")),
            &hash,
            data.len() as i64,
        );

        // dry-run MUST match actual run and report Held (not FinalizedCommitted).
        let mut dry_req = RecoverRequest::new("h1");
        dry_req.dry_run = true;
        let dry_rep = db.recover_journal(&dry_req).unwrap();
        assert_eq!(dry_rep.entries[0].action, RecoverAction::Held);

        let mut req = RecoverRequest::new("h1");
        req.dry_run = false;
        let rep = db.recover_journal(&req).unwrap();
        assert_eq!(rep.entries[0].journal_id, jid);
        assert_eq!(rep.entries[0].action, RecoverAction::Held);
        // Must NOT be double-registered in `files`!
        let file_cnt: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM files WHERE storage_key = ?1 AND rel_path = 'ret.jpg'",
                params![dst_sk],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(file_cnt, 0);

        // Also test hardlink alias to a retained file (different rel_path, same physical file)!
        let alias_path = dst_root.join("ret_hardlink_alias.jpg");
        fs::hard_link(dst_root.join("ret.jpg"), &alias_path).unwrap();
        let j_alias = insert_open_journal(
            &db,
            JournalOpType::Backup,
            JournalState::Verified,
            Some(aid),
            Some(fid),
            Some(("hot", "ret.jpg")),
            Some(("archive", "ret_hardlink_alias.jpg")),
            &hash,
            data.len() as i64,
        );
        let dry_alias = db.recover_journal(&dry_req).unwrap();
        assert_eq!(
            dry_alias
                .entries
                .iter()
                .find(|e| e.journal_id == j_alias)
                .unwrap()
                .action,
            RecoverAction::Held
        );
        let rep_alias = db.recover_journal(&req).unwrap();
        assert_eq!(
            rep_alias
                .entries
                .iter()
                .find(|e| e.journal_id == j_alias)
                .unwrap()
                .action,
            RecoverAction::Held
        );
        let alias_cnt: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM files WHERE storage_key = ?1 AND rel_path = 'ret_hardlink_alias.jpg'",
                params![dst_sk],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(alias_cnt, 0);
    }

    #[test]
    fn review_p2_concurrent_pending_reference_mutation_between_plan_and_apply_is_held() {
        let (dir, db, src_root, _dst_root) = seed_env();
        let data = b"PENDING-REF-RACE";
        let (aid, _, fid, hash) = seed_file_record(&db, "hot", "p.jpg", data);
        fs::write(src_root.join("p.jpg"), data).unwrap();
        let jid = insert_open_journal(
            &db,
            JournalOpType::Backup,
            JournalState::Planned,
            Some(aid),
            Some(fid),
            Some(("hot", "p.jpg")),
            Some(("archive", "p.jpg")),
            &hash,
            data.len() as i64,
        );

        let db_path = dir.path().join("catalog.db");
        let hook = |entry_id: i64| {
            let other = CatalogStore::open(&db_path).unwrap();
            other
                .conn()
                .execute(
                    "UPDATE journal_pending SET asset_id = NULL WHERE id = ?1",
                    params![entry_id],
                )
                .unwrap();
        };
        let hooks = RecoverTestHooks {
            before_apply_entry: Some(&hook),
            force_missing_file_identity: false,
        };

        let mut req = RecoverRequest::new("h1");
        req.dry_run = false;
        let rep = db.recover_journal_with_hook(&req, &hooks).unwrap();
        assert_eq!(rep.entries[0].journal_id, jid);
        assert_eq!(rep.entries[0].action, RecoverAction::Held);
        assert_eq!(db.get_journal_entry(jid).unwrap().unwrap().state, "planned");
        assert_eq!(db.count_pending_journal().unwrap(), 1);
        assert!(!rep.readiness_after.ready);
    }

    #[test]
    fn review3_p1_self_backup_hardlink_is_held_in_dry_run_and_apply() {
        let (_dir, db, src_root, dst_root) = seed_env();
        let data = b"SELF-BACKUP-DATA";
        let (aid, _, fid, hash) = seed_file_record(&db, "hot", "sb.jpg", data);
        let sp = src_root.join("sb.jpg");
        let dp = dst_root.join("sb.jpg");
        fs::write(&sp, data).unwrap();
        // Replace dst with a hardlink to src (same physical file, no independent backup copy!)
        fs::hard_link(&sp, &dp).unwrap();

        let jid = insert_open_journal(
            &db,
            JournalOpType::Backup,
            JournalState::Verified,
            Some(aid),
            Some(fid),
            Some(("hot", "sb.jpg")),
            Some(("archive", "sb.jpg")),
            &hash,
            data.len() as i64,
        );

        let mut dry_req = RecoverRequest::new("h1");
        dry_req.dry_run = true;
        assert_eq!(
            db.recover_journal(&dry_req).unwrap().entries[0].action,
            RecoverAction::Held
        );

        let mut req = RecoverRequest::new("h1");
        req.dry_run = false;
        let rep = db.recover_journal(&req).unwrap();
        assert_eq!(rep.entries[0].journal_id, jid);
        assert_eq!(rep.entries[0].action, RecoverAction::Held);
        assert!(!rep.readiness_after.ready);
    }

    #[test]
    fn review3_p1_dst_disappearing_before_commit_is_held_for_move_and_backup() {
        let (_dir, db, _src_root, dst_root) = seed_env();
        let data = b"DISAPPEAR-MOVE";
        let (aid, _, fid, hash) = seed_file_record(&db, "hot", "gone.jpg", data);
        let dp = dst_root.join("gone.jpg");
        fs::write(&dp, data).unwrap();
        let jid = insert_open_journal(
            &db,
            JournalOpType::Move,
            JournalState::Verified,
            Some(aid),
            Some(fid),
            Some(("hot", "gone.jpg")),
            Some(("archive", "gone.jpg")),
            &hash,
            data.len() as i64,
        );

        let dp_clone = dp.clone();
        let hook = move |_: i64| {
            let _ = fs::remove_file(&dp_clone);
        };
        let hooks = RecoverTestHooks {
            before_apply_entry: Some(&hook),
            force_missing_file_identity: false,
        };
        let mut req = RecoverRequest::new("h1");
        req.dry_run = false;
        let rep = db.recover_journal_with_hook(&req, &hooks).unwrap();
        assert_eq!(rep.entries[0].journal_id, jid);
        assert_eq!(rep.entries[0].action, RecoverAction::Held);
        assert!(!rep.readiness_after.ready);
    }

    #[test]
    fn review3_p1_rollback_and_resolve_superseded_reverify_grounds_in_tx() {
        let (dir, db, src_root, dst_root) = seed_env();
        let data = b"REVERIFY-ROLLBACK";
        let (aid, _, fid, hash) = seed_file_record(&db, "hot", "rb.jpg", data);
        fs::write(src_root.join("rb.jpg"), data).unwrap();

        // 1. Copied backup with missing dst -> dst appears before RollBack apply -> MUST Hold!
        let j_rb = insert_open_journal(
            &db,
            JournalOpType::Backup,
            JournalState::Copied,
            Some(aid),
            Some(fid),
            Some(("hot", "rb.jpg")),
            Some(("archive", "rb.jpg")),
            &hash,
            data.len() as i64,
        );
        let dst_rb = dst_root.join("rb.jpg");
        let hook_rb = move |id: i64| {
            if id == j_rb {
                fs::write(&dst_rb, data).unwrap();
            }
        };
        let mut req = RecoverRequest::new("h1");
        req.dry_run = false;
        let rep_rb = db
            .recover_journal_with_hook(
                &req,
                &RecoverTestHooks {
                    before_apply_entry: Some(&hook_rb),
                    force_missing_file_identity: false,
                },
            )
            .unwrap();
        assert_eq!(rep_rb.entries[0].action, RecoverAction::Held);
        assert_eq!(db.get_journal_entry(j_rb).unwrap().unwrap().state, "copied");

        // Clear j_rb, then test ResolveSuperseded where catalog row turns `missing` before apply.
        db.update_journal_state(j_rb, JournalState::Failed, None, Some("reset"))
            .unwrap();
        let (_, _, dst_fid, _) = {
            let dst_sk = db.resolve_storage_key("archive").unwrap().unwrap();
            let cid: i64 = db
                .conn()
                .query_row("SELECT content_id FROM files WHERE id = ?1", params![fid], |r| r.get(0))
                .unwrap();
            db.conn()
                .execute(
                    "INSERT INTO files (storage_key, rel_path, file_name, file_stem, ext, byte_size, mtime_ns, content_id, asset_id, role, presence, created_at, updated_at)
                     VALUES (?1, 'rb.jpg', 'rb.jpg', 'rb', 'jpg', ?2, 1000, ?3, ?4, 'backup', 'present', 1000, 1000)",
                    params![dst_sk, data.len() as i64, cid, aid],
                )
                .unwrap();
            (aid, cid, db.conn().last_insert_rowid(), hash.clone())
        };
        let j_sup = insert_open_journal(
            &db,
            JournalOpType::Backup,
            JournalState::Planned,
            Some(aid),
            Some(fid),
            Some(("hot", "rb.jpg")),
            Some(("archive", "rb.jpg")),
            &hash,
            data.len() as i64,
        );
        let db_path = dir.path().join("catalog.db");
        let hook_sup = move |id: i64| {
            if id == j_sup {
                let other = CatalogStore::open(&db_path).unwrap();
                other
                    .conn()
                    .execute(
                        "UPDATE files SET presence = 'missing' WHERE id = ?1",
                        params![dst_fid],
                    )
                    .unwrap();
            }
        };
        let rep_sup = db
            .recover_journal_with_hook(
                &req,
                &RecoverTestHooks {
                    before_apply_entry: Some(&hook_sup),
                    force_missing_file_identity: false,
                },
            )
            .unwrap();
        assert_eq!(rep_sup.entries[0].action, RecoverAction::Held);
        assert_eq!(db.get_journal_entry(j_sup).unwrap().unwrap().state, "planned");
    }

    #[test]
    fn review3_p1_move_rollback_holds_when_source_catalog_row_changed() {
        let (_dir, db, src_root, _dst_root) = seed_env();
        let data_a = b"MOVE-RB-A";
        let data_b = b"MOVE-RB-B";
        let (aid_a, _, fid_a, hash_a) = seed_file_record(&db, "hot", "mrb.jpg", data_a);
        let (aid_b, cid_b, _, _) = seed_file_record(&db, "hot", "mrb_b.jpg", data_b);
        fs::write(src_root.join("mrb.jpg"), data_a).unwrap();

        let jid = insert_open_journal(
            &db,
            JournalOpType::Move,
            JournalState::Planned,
            Some(aid_a),
            Some(fid_a),
            Some(("hot", "mrb.jpg")),
            Some(("archive", "mrb.jpg")),
            &hash_a,
            data_a.len() as i64,
        );
        // Update catalog row for fid_a to B while disk still has A -> rollback must Hold!
        db.conn()
            .execute(
                "UPDATE files SET content_id = ?1, asset_id = ?2 WHERE id = ?3",
                params![cid_b, aid_b, fid_a],
            )
            .unwrap();

        let mut req = RecoverRequest::new("h1");
        req.dry_run = false;
        let rep = db.recover_journal(&req).unwrap();
        assert_eq!(rep.entries[0].journal_id, jid);
        assert_eq!(rep.entries[0].action, RecoverAction::Held);
    }

    #[test]
    fn review3_p1_ingest_holds_when_external_source_missing_or_different_host() {
        let (dir, db, _src_root, _dst_root) = seed_env();
        db.upsert_host("h2", "OtherPC", "windows").unwrap();
        let data = b"INGEST-EXT-DATA";
        let hash = blake3::hash(data).to_hex().to_string();
        let ext_path = dir.path().join("external_card.jpg");

        // 1. Both external source and dst missing on same host -> MUST Hold!
        let j_missing = insert_open_journal(
            &db,
            JournalOpType::Ingest,
            JournalState::Verified,
            None,
            None,
            None,
            Some(("hot", "ing1.jpg")),
            &hash,
            data.len() as i64,
        );
        db.conn()
            .execute(
                "UPDATE journal_history SET src_rel_path = ?1 WHERE id = ?2",
                params![ext_path.to_str().unwrap(), j_missing],
            )
            .unwrap();

        let mut req = RecoverRequest::new("h1");
        req.dry_run = false;
        let rep = db.recover_journal(&req).unwrap();
        assert_eq!(rep.entries[0].journal_id, j_missing);
        assert_eq!(rep.entries[0].action, RecoverAction::Held);

        // 2. Different host ('h2') owning external source -> MUST Hold (even if file exists locally)!
        fs::write(&ext_path, data).unwrap();
        let j_other_host = db
            .insert_journal_entry(&crate::model::JournalEntryInput {
                op_group_id: "grp-ing".to_string(),
                op_type: JournalOpType::Ingest,
                state: JournalState::Planned,
                host_id: Some("h2".to_string()),
                asset_id: None,
                file_id: None,
                src_storage_id: None,
                src_rel_path: Some(ext_path.to_str().unwrap().to_string()),
                dst_storage_id: Some("hot".to_string()),
                dst_rel_path: Some("ing2.jpg".to_string()),
                expected_algo: Some("blake3".to_string()),
                expected_hash: Some(hash.clone()),
                actual_hash: None,
                byte_size: Some(data.len() as i64),
                error_message: None,
            })
            .unwrap();
        let rep2 = db.recover_journal(&req).unwrap();
        assert_eq!(
            rep2.entries
                .iter()
                .find(|e| e.journal_id == j_other_host)
                .unwrap()
                .action,
            RecoverAction::Held
        );

        // 3. Same host ('h1') with intact external source and missing dst -> RolledBack!
        // (j_missing now sees ext_path matching data)
        assert_eq!(
            rep2.entries
                .iter()
                .find(|e| e.journal_id == j_missing)
                .unwrap()
                .action,
            RecoverAction::RolledBack
        );
    }

    #[test]
    fn review3_p2_scan_tmp_files_detects_catalog_tmp_naming_and_protects_catalog_original() {
        let (_dir, db, src_root, dst_root) = seed_env();
        let data = b"ORIGINAL-FILE";
        let _ = seed_file_record(&db, "hot", "original.jpg", data);
        let orig_path = src_root.join("original.jpg");
        fs::write(&orig_path, data).unwrap();

        // Create an actual tmp file `.wingpv-tmp-42-<uuid>` under archive/sub
        let sub = dst_root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        let catalog_tmp = sub.join(".wingpv-tmp-42-0193f1a2-b3c4-7000-8000-123456789abc");
        fs::write(&catalog_tmp, b"partial-catalog-tmp").unwrap();

        // Even if an internal candidate points to `hot/original.jpg`, it MUST NOT be deleted!
        let cand = {
            let f = fs::File::open(&orig_path).unwrap();
            OwnedTmpCandidate::from_open_file(None, "hot", "original.jpg", &f)
        };
        let cands = [cand];
        let mut req = RecoverRequest::new("h1");
        req.dry_run = false;
        req.scan_tmp_files = true;
        req.cleanup_candidates = &cands;

        let rep = db.recover_journal(&req).unwrap();
        assert_eq!(rep.tmp_removed_count, 0);
        assert_eq!(fs::read(&orig_path).unwrap(), data);
        assert_eq!(fs::read(&catalog_tmp).unwrap(), b"partial-catalog-tmp");
        assert!(rep
            .retained_artifacts
            .iter()
            .any(|a| a.journal_id == Some(42) && a.path.contains(".wingpv-tmp-42-")));
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_open_journal_with_msg(
        db: &CatalogStore,
        op_type: JournalOpType,
        state: JournalState,
        aid: Option<i64>,
        fid: Option<i64>,
        src: Option<(&str, &str)>,
        dst: Option<(&str, &str)>,
        hash: &str,
        size: i64,
        error_message: Option<String>,
    ) -> i64 {
        let input = crate::model::JournalEntryInput {
            op_group_id: "grp-test".to_string(),
            op_type,
            state,
            host_id: Some("h1".to_string()),
            asset_id: aid,
            file_id: fid,
            src_storage_id: src.map(|(s, _)| s.to_string()),
            src_rel_path: src.map(|(_, p)| p.to_string()),
            dst_storage_id: dst.map(|(s, _)| s.to_string()),
            dst_rel_path: dst.map(|(_, p)| p.to_string()),
            expected_algo: Some("blake3".to_string()),
            expected_hash: Some(hash.to_string()),
            actual_hash: (state == JournalState::Verified).then(|| hash.to_string()),
            byte_size: Some(size),
            error_message,
        };
        db.insert_journal_entry(&input).unwrap()
    }

    fn seed_retained_via_d9(
        db: &CatalogStore,
        file_id: i64,
        kind: RetentionKind,
        held_rel_path: &str,
    ) -> i64 {
        let out = db
            .put_to_retention(&crate::repo::PutToRetentionRequest {
                op_group_id: "grp-d9-seed",
                host_id: "h1",
                file_id,
                kind,
                held_rel_path,
                reason: "seed test",
                expires_ns: (kind == RetentionKind::Trash).then_some(2_000_000_000_000_000_000),
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap();
        out.event_id.expect("put_to_retention must return event_id")
    }

    #[test]
    fn review3_p2_d7_d8_d9_reopen_matrix_and_two_connection_recovery() {
        let (dir, db, src_root, dst_root) = seed_env();
        let d_q = b"QUAR-DATA";
        let d_qt = b"Q2T-DATA";
        let d_r = b"REST-DATA";
        let d_tr = b"TREST-DATA";
        let (aq, _, fq, hq) = seed_file_record(&db, "hot", "q.jpg", d_q);
        let (aqt, _, fqt, hqt) = seed_file_record(&db, "hot", "qt.jpg", d_qt);
        let (ar, _, fr, hr) = seed_file_record(&db, "hot", "r.jpg", d_r);
        let (atr, _, ftr, htr) = seed_file_record(&db, "hot", "tr.jpg", d_tr);

        fs::write(src_root.join("q.jpg"), d_q).unwrap();
        fs::write(src_root.join("qt.jpg"), d_qt).unwrap();
        fs::write(src_root.join("r.jpg"), d_r).unwrap();
        fs::write(src_root.join("tr.jpg"), d_tr).unwrap();

        // Create genuine active retained states via D9 `put_to_retention` for retention-source ops.
        let ev_qt = seed_retained_via_d9(&db, fqt, RetentionKind::Quarantine, ".q/qt.jpg");
        let ev_r = seed_retained_via_d9(&db, fr, RetentionKind::Quarantine, ".q/r.jpg");
        let ev_tr = seed_retained_via_d9(&db, ftr, RetentionKind::Trash, ".t/tr.jpg");

        let jq = insert_open_journal(
            &db,
            JournalOpType::Quarantine,
            JournalState::Copied,
            Some(aq),
            Some(fq),
            Some(("hot", "q.jpg")),
            Some(("hot", ".q/q.jpg")),
            &hq,
            d_q.len() as i64,
        );
        let jqt = insert_open_journal_with_msg(
            &db,
            JournalOpType::QuarantineToTrash,
            JournalState::Planned,
            Some(aqt),
            None,
            Some(("hot", ".q/qt.jpg")),
            Some(("hot", ".t/qt.jpg")),
            &hqt,
            d_qt.len() as i64,
            Some(format!(
                "d9_recovery={}",
                serde_json::json!({
                    "op": "quarantine_to_trash",
                    "source_event_id": ev_qt,
                    "reason": "move",
                    "expires_ns": 2_000_000_000_000_000_000i64,
                    "restore_role": "original",
                })
            )),
        );
        let jr = insert_open_journal_with_msg(
            &db,
            JournalOpType::Restore,
            JournalState::Planned,
            Some(ar),
            None,
            Some(("hot", ".q/r.jpg")),
            Some(("hot", "restored/r.jpg")),
            &hr,
            d_r.len() as i64,
            Some(format!(
                "d9_recovery={}",
                serde_json::json!({
                    "op": "restore",
                    "event_id": ev_r,
                    "dst_storage_id": "hot",
                    "dst_rel_path": "restored/r.jpg",
                    "restore_role": "original",
                })
            )),
        );
        let jtr = insert_open_journal_with_msg(
            &db,
            JournalOpType::TrashRestore,
            JournalState::Verified,
            Some(atr),
            None,
            Some(("hot", ".t/tr.jpg")),
            Some(("hot", "restored/tr.jpg")),
            &htr,
            d_tr.len() as i64,
            Some(format!(
                "d9_recovery={}",
                serde_json::json!({
                    "op": "trash_restore",
                    "event_id": ev_tr,
                    "dst_storage_id": "hot",
                    "dst_rel_path": "restored/tr.jpg",
                    "restore_role": "original",
                })
            )),
        );
        // Close DB (simulate crash without cleanup) and reopen via 2 separate connections.
        drop(db);

        let db_path = dir.path().join("catalog.db");
        let conn1 = CatalogStore::open(&db_path).unwrap();
        let conn2 = CatalogStore::open(&db_path).unwrap();

        // Recover with limit=2 first (partial recovery), then finish with conn2.
        let mut req_part = RecoverRequest::new("h1");
        req_part.dry_run = false;
        req_part.limit = Some(2);
        let rep1 = conn1.recover_journal(&req_part).unwrap();
        assert_eq!(rep1.entries.len(), 2);

        let mut req_all = RecoverRequest::new("h1");
        req_all.dry_run = false;
        let rep2 = conn2.recover_journal(&req_all).unwrap();
        let _ = rep2;

        // Verify expected states: jq/jqt/jr rolled back, jtr (verified) held for D9 review.
        assert_eq!(conn1.get_journal_entry(jq).unwrap().unwrap().state, "rolled_back");
        assert_eq!(conn1.get_journal_entry(jqt).unwrap().unwrap().state, "rolled_back");
        assert_eq!(conn1.get_journal_entry(jr).unwrap().unwrap().state, "rolled_back");
        assert_eq!(conn1.get_journal_entry(jtr).unwrap().unwrap().state, "verified");
        assert!(!conn1.check_migration_readiness().unwrap().ready);
        let _ = dst_root;
    }

    #[test]
    fn review3_p1_parent_junction_outside_root_is_held_even_when_file_missing() {
        let (dir, db, src_root, dst_root) = seed_env();
        let data = b"JUNCTION-DATA";
        let (aid, _, fid, hash) = seed_file_record(&db, "hot", "sub/x.jpg", data);
        fs::create_dir_all(dst_root.join("sub")).unwrap();
        fs::write(dst_root.join("sub/x.jpg"), data).unwrap();

        let outside = dir.path().join("outside_empty");
        fs::create_dir_all(&outside).unwrap();
        let sub_link = src_root.join("sub");
        #[cfg(windows)]
        let linked = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                sub_link.to_str().unwrap(),
                outside.to_str().unwrap(),
            ])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside, &sub_link).is_ok();
        #[cfg(not(any(unix, windows)))]
        let linked = false;

        if !linked {
            return;
        }

        let jid = insert_open_journal(
            &db,
            JournalOpType::Move,
            JournalState::Verified,
            Some(aid),
            Some(fid),
            Some(("hot", "sub/x.jpg")),
            Some(("archive", "sub/x.jpg")),
            &hash,
            data.len() as i64,
        );

        let mut req = RecoverRequest::new("h1");
        req.dry_run = false;
        let rep = db.recover_journal(&req).unwrap();
        assert_eq!(rep.entries[0].journal_id, jid);
        assert_eq!(rep.entries[0].action, RecoverAction::Held);
        assert!(!rep.readiness_after.ready);
    }

    fn assert_d9_held(db: &CatalogStore, jid: i64) {
        let journal = || {
            db.conn()
                .query_row(
                    "SELECT h.*, p.* FROM journal_history h JOIN journal_pending p USING(id)
                     WHERE h.id = ?1",
                    [jid],
                    |row| {
                        (0..row.as_ref().column_count())
                            .map(|i| row.get(i))
                            .collect::<rusqlite::Result<Vec<rusqlite::types::Value>>>()
                    },
                )
                .unwrap()
        };
        let before = journal();
        for dry_run in [true, false] {
            let mut req = RecoverRequest::new("h1");
            req.dry_run = dry_run;
            let rep = db.recover_journal(&req).unwrap();
            assert_eq!(rep.entries.len(), 1);
            assert_eq!(rep.entries[0].journal_id, jid);
            assert_eq!(
                rep.entries[0].action,
                RecoverAction::Held,
                "{:?}",
                rep.entries[0]
            );
            assert!(!rep.readiness_after.ready);
            assert_eq!(journal(), before);
        }
    }

    fn assert_d9_rollback(db: &CatalogStore, jid: i64) {
        let mut req = RecoverRequest::new("h1");
        req.dry_run = false;
        let rep = db.recover_journal(&req).unwrap();
        assert_eq!(rep.entries[0].journal_id, jid);
        assert_eq!(rep.entries[0].action, RecoverAction::RolledBack);
        assert!(rep.readiness_after.ready);
    }

    #[test]
    fn issue95_d9_history_path_mismatch_holds() {
        for (op, kind, dst) in [
            (JournalOpType::TrashDelete, RetentionKind::Trash, ".t/a.jpg"),
            (
                JournalOpType::TrashRestore,
                RetentionKind::Trash,
                "restored.jpg",
            ),
            (
                JournalOpType::Restore,
                RetentionKind::Quarantine,
                "restored.jpg",
            ),
            (
                JournalOpType::QuarantineToTrash,
                RetentionKind::Quarantine,
                ".trash/a.jpg",
            ),
        ] {
            let (_dir, db, root, _) = seed_env();
            let (aid, _, fid, hash) = seed_file_record(&db, "hot", "a.jpg", b"AAAA");
            fs::write(root.join("a.jpg"), b"AAAA").unwrap();
            let held = ".t/a.jpg";
            let event = seed_retained_via_d9(&db, fid, kind, held);
            let key = if op == JournalOpType::QuarantineToTrash {
                "source_event_id"
            } else {
                "event_id"
            };
            let meta = serde_json::json!({"op": op.as_str(), (key): event});
            let jid = insert_open_journal_with_msg(
                &db,
                op,
                JournalState::Planned,
                Some(aid),
                None,
                Some(("hot", held)),
                Some(("hot", dst)),
                &hash,
                4,
                Some(format!("d9_recovery={meta}")),
            );
            let set_path = |path: &str| {
                assert_eq!(
                    db.conn()
                        .execute(
                            "UPDATE retention_history SET held_path=?1 WHERE event_id=?2",
                            params![path, event],
                        )
                        .unwrap(),
                    1
                );
            };
            set_path(".t/other.jpg");
            let history = db.get_retention_history(event).unwrap().unwrap();
            let active = db.get_active_retention(event).unwrap().unwrap();
            assert_d9_held(&db, jid);
            assert_eq!(db.get_retention_history(event).unwrap().unwrap(), history);
            assert_eq!(db.get_active_retention(event).unwrap().unwrap(), active);
            assert_eq!(fs::read(root.join(held)).unwrap(), b"AAAA");
            assert!(!root.join(".t/other.jpg").exists());
            if dst != held {
                assert!(!root.join(dst).exists());
            }
            set_path(held);
            assert_d9_rollback(&db, jid);
        }
    }

    #[test]
    fn issue95_d9_source_catalog_mismatch_holds() {
        for op in [JournalOpType::TrashPut, JournalOpType::Quarantine] {
            let (_dir, db, root, _) = seed_env();
            let (aid, cid, fid, hash) = seed_file_record(&db, "hot", "a.jpg", b"AAAA");
            let (other_aid, other_cid, _, _) = seed_file_record(&db, "hot", "b.jpg", b"BBBB");
            fs::write(root.join("a.jpg"), b"AAAA").unwrap();
            let jid = insert_open_journal(
                &db,
                op,
                JournalState::Planned,
                Some(aid),
                Some(fid),
                Some(("hot", "a.jpg")),
                Some(("hot", ".t/a.jpg")),
                &hash,
                4,
            );
            let set_source = |content: i64, asset: i64| {
                assert_eq!(
                    db.conn()
                        .execute(
                            "UPDATE files SET content_id=?1, asset_id=?2 WHERE id=?3",
                            params![content, asset, fid],
                        )
                        .unwrap(),
                    1
                );
            };
            set_source(other_cid, other_aid);
            assert_d9_held(&db, jid);
            assert_eq!(fs::read(root.join("a.jpg")).unwrap(), b"AAAA");
            assert!(!root.join(".t/a.jpg").exists());
            set_source(cid, aid);
            assert_d9_rollback(&db, jid);
        }
    }

    #[test]
    fn review4_p1_d9_source_retained_verification_distinguishes_valid_and_missing() {
        let (_dir, db, src_root, _dst_root) = seed_env();

        // Valid trash_delete and trash_restore backed by real active retained rows.
        let d_td = b"TD-VALID";
        let (atd, _, ftd, htd) = seed_file_record(&db, "hot", "td.jpg", d_td);
        fs::write(src_root.join("td.jpg"), d_td).unwrap();
        let ev_td = seed_retained_via_d9(&db, ftd, RetentionKind::Trash, ".t/td.jpg");

        let d_tr = b"TR-VALID";
        let (atr, _, ftr, htr) = seed_file_record(&db, "hot", "tr.jpg", d_tr);
        fs::write(src_root.join("tr.jpg"), d_tr).unwrap();
        let ev_tr = seed_retained_via_d9(&db, ftr, RetentionKind::Trash, ".t/tr.jpg");

        // Orphaned file on disk matching hash, but NO active retained row for event_id=42.
        let d_orphan = b"ORPHAN-RET";
        let h_orphan = blake3::hash(d_orphan).to_hex().to_string();
        fs::create_dir_all(src_root.join(".q")).unwrap();
        fs::write(src_root.join(".q/orphan.jpg"), d_orphan).unwrap();

        let j_td_ok = insert_open_journal_with_msg(
            &db,
            JournalOpType::TrashDelete,
            JournalState::Planned,
            Some(atd),
            None,
            Some(("hot", ".t/td.jpg")),
            Some(("hot", ".t/td.jpg")),
            &htd,
            d_td.len() as i64,
            Some(format!(
                "d9_recovery={}",
                serde_json::json!({ "op": "trash_delete", "event_id": ev_td })
            )),
        );
        let j_tr_ok = insert_open_journal_with_msg(
            &db,
            JournalOpType::TrashRestore,
            JournalState::Copied,
            Some(atr),
            None,
            Some(("hot", ".t/tr.jpg")),
            Some(("hot", "restored/tr.jpg")),
            &htr,
            d_tr.len() as i64,
            Some(format!(
                "d9_recovery={}",
                serde_json::json!({
                    "op": "trash_restore",
                    "event_id": ev_tr,
                    "dst_storage_id": "hot",
                    "dst_rel_path": "restored/tr.jpg",
                })
            )),
        );
        // Exact repro: restore/planned, file_id=NULL, event_id=42, no retained row -> Held.
        let j_missing_ret = insert_open_journal_with_msg(
            &db,
            JournalOpType::Restore,
            JournalState::Planned,
            None,
            None,
            Some(("hot", ".q/orphan.jpg")),
            Some(("hot", "restored/orphan.jpg")),
            &h_orphan,
            d_orphan.len() as i64,
            Some(format!(
                "d9_recovery={}",
                serde_json::json!({
                    "op": "restore",
                    "event_id": 42,
                    "dst_storage_id": "hot",
                    "dst_rel_path": "restored/orphan.jpg",
                })
            )),
        );
        // Wrong kind: Restore expects Quarantine, but ev_tr is Trash -> Held.
        let j_wrong_kind = insert_open_journal_with_msg(
            &db,
            JournalOpType::Restore,
            JournalState::Planned,
            Some(atr),
            None,
            Some(("hot", ".t/tr.jpg")),
            Some(("hot", "restored/wrong_kind.jpg")),
            &htr,
            d_tr.len() as i64,
            Some(format!(
                "d9_recovery={}",
                serde_json::json!({
                    "op": "restore",
                    "event_id": ev_tr,
                    "dst_storage_id": "hot",
                    "dst_rel_path": "restored/wrong_kind.jpg",
                })
            )),
        );
        // Missing d9_recovery metadata on trash_delete -> Held.
        let j_no_meta = insert_open_journal_with_msg(
            &db,
            JournalOpType::TrashDelete,
            JournalState::Planned,
            Some(atd),
            None,
            Some(("hot", ".t/td.jpg")),
            Some(("hot", ".t/td.jpg")),
            &htd,
            d_td.len() as i64,
            None,
        );

        let mut req = RecoverRequest::new("h1");
        req.dry_run = false;
        let rep = db.recover_journal(&req).unwrap();
        let action_of = |id: i64| {
            rep.entries
                .iter()
                .find(|e| e.journal_id == id)
                .unwrap()
                .action
        };
        assert_eq!(action_of(j_td_ok), RecoverAction::RolledBack);
        assert_eq!(action_of(j_tr_ok), RecoverAction::RolledBack);
        assert_eq!(action_of(j_missing_ret), RecoverAction::Held);
        assert_eq!(action_of(j_wrong_kind), RecoverAction::Held);
        assert_eq!(action_of(j_no_meta), RecoverAction::Held);
        assert!(!rep.readiness_after.ready);
    }

    #[test]
    fn review4_p2_tx_reverify_detects_modified_journal_row_fields() {
        let (dir, db, src_root, dst_root) = seed_env();
        let data = b"ROW-MUTATION-RACE";
        let (aid, _, fid, hash) = seed_file_record(&db, "hot", "x.jpg", data);
        fs::write(src_root.join("x.jpg"), data).unwrap();
        fs::write(dst_root.join("x.jpg"), data).unwrap();

        let jid = insert_open_journal(
            &db,
            JournalOpType::Backup,
            JournalState::Verified,
            Some(aid),
            Some(fid),
            Some(("hot", "x.jpg")),
            Some(("archive", "x.jpg")),
            &hash,
            data.len() as i64,
        );

        let db_path = dir.path().join("catalog.db");
        let hook = |entry_id: i64| {
            let other = CatalogStore::open(&db_path).unwrap();
            other
                .conn()
                .execute(
                    "UPDATE journal_history SET dst_rel_path = 'different.jpg' WHERE id = ?1",
                    params![entry_id],
                )
                .unwrap();
        };
        let hooks = RecoverTestHooks {
            before_apply_entry: Some(&hook),
            force_missing_file_identity: false,
        };

        let mut req = RecoverRequest::new("h1");
        req.dry_run = false;
        let rep = db.recover_journal_with_hook(&req, &hooks).unwrap();
        assert_eq!(rep.entries[0].journal_id, jid);
        assert_eq!(rep.entries[0].action, RecoverAction::SkippedAlreadyChanged);
        assert_eq!(db.get_journal_entry(jid).unwrap().unwrap().state, "verified");
        assert!(!rep.readiness_after.ready);

        let dst_sk = db.resolve_storage_key("archive").unwrap().unwrap();
        let cnt: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM files WHERE storage_key = ?1",
                params![dst_sk],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cnt, 0);
    }

    #[test]
    fn review4_p2_ingest_saves_absolute_path_and_recover_holds_relative_path() {
        let (_dir, db, _src_root, _dst_root) = seed_env();
        let rel = Path::new("Cargo.toml");
        assert!(rel.exists(), "expected Cargo.toml in crate working directory");
        let bytes = fs::read(rel).unwrap();
        let hash = blake3::hash(&bytes).to_hex().to_string();

        // 1. New ingest must persist an absolute `src_rel_path` even when given a relative path.
        let scan_run_id = db.start_scan_run("hot", "ingest").unwrap();
        let out = db
            .ingest_file_to_storage(&crate::repo::IngestFileRequest {
                op_group_id: "grp-ing-rel",
                host_id: "h1",
                dst_storage_id: "hot",
                expected_dst_root: None,
                dst_rel_path: "ingested/cargo.toml",
                src_path: rel,
                scan_run_id,
                media_kind: wing_photovault_core::model::MediaKind::Other,
                format: "toml",
                metadata: None,
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap();
        let j_ing = out.journal_id.expect("ingest must record journal_id");
        let stored = db
            .get_journal_entry(j_ing)
            .unwrap()
            .unwrap()
            .src_rel_path
            .unwrap();
        assert!(
            Path::new(&stored).is_absolute(),
            "expected absolute src_rel_path, got '{stored}'"
        );

        // 2. Existing open ingest entry with a relative `src_rel_path` MUST be Held even if
        //    the current working directory happens to contain a file with the same hash.
        let j_rel = db
            .insert_journal_entry(&crate::model::JournalEntryInput {
                op_group_id: "grp-ing-old-rel".to_string(),
                op_type: JournalOpType::Ingest,
                state: JournalState::Planned,
                host_id: Some("h1".to_string()),
                asset_id: None,
                file_id: None,
                src_storage_id: None,
                src_rel_path: Some("Cargo.toml".to_string()),
                dst_storage_id: Some("hot".to_string()),
                dst_rel_path: Some("ingested/missing.toml".to_string()),
                expected_algo: Some("blake3".to_string()),
                expected_hash: Some(hash),
                actual_hash: None,
                byte_size: Some(bytes.len() as i64),
                error_message: None,
            })
            .unwrap();

        let mut req = RecoverRequest::new("h1");
        req.dry_run = false;
        let rep = db.recover_journal(&req).unwrap();
        let entry = rep.entries.iter().find(|e| e.journal_id == j_rel).unwrap();
        assert_eq!(entry.action, RecoverAction::Held);
        assert!(!rep.readiness_after.ready);
    }

    #[test]
    fn review4_p2_two_connections_racing_same_journal_id_commits_once() {
        let (dir, db, src_root, dst_root) = seed_env();
        let data = b"SAME-ID-RACE";
        let (aid, _, fid, hash) = seed_file_record(&db, "hot", "race.jpg", data);
        fs::write(src_root.join("race.jpg"), data).unwrap();
        fs::write(dst_root.join("race.jpg"), data).unwrap();

        let jid = insert_open_journal(
            &db,
            JournalOpType::Backup,
            JournalState::Verified,
            Some(aid),
            Some(fid),
            Some(("hot", "race.jpg")),
            Some(("archive", "race.jpg")),
            &hash,
            data.len() as i64,
        );
        drop(db);

        let db_path = dir.path().join("catalog.db");
        let conn1 = CatalogStore::open(&db_path).unwrap();
        let conn2_action = std::cell::RefCell::new(None);
        let hook = |entry_id: i64| {
            if entry_id == jid {
                let conn2 = CatalogStore::open(&db_path).unwrap();
                let mut req2 = RecoverRequest::new("h1");
                req2.dry_run = false;
                let rep2 = conn2.recover_journal(&req2).unwrap();
                let act = rep2
                    .entries
                    .iter()
                    .find(|e| e.journal_id == jid)
                    .unwrap()
                    .action;
                *conn2_action.borrow_mut() = Some(act);
            }
        };
        let hooks = RecoverTestHooks {
            before_apply_entry: Some(&hook),
            force_missing_file_identity: false,
        };

        let mut req1 = RecoverRequest::new("h1");
        req1.dry_run = false;
        let rep1 = conn1.recover_journal_with_hook(&req1, &hooks).unwrap();
        assert_eq!(*conn2_action.borrow(), Some(RecoverAction::FinalizedCommitted));
        assert_eq!(rep1.entries[0].journal_id, jid);
        assert_eq!(rep1.entries[0].action, RecoverAction::SkippedAlreadyChanged);
        assert_eq!(conn1.get_journal_entry(jid).unwrap().unwrap().state, "committed");

        let dst_sk = conn1.resolve_storage_key("archive").unwrap().unwrap();
        let file_cnt: i64 = conn1
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM files WHERE storage_key = ?1 AND rel_path = 'race.jpg'",
                params![dst_sk],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(file_cnt, 1);
        let pending_cnt: i64 = conn1
            .conn()
            .query_row("SELECT COUNT(*) FROM journal_pending", [], |r| r.get(0))
            .unwrap();
        assert_eq!(pending_cnt, 0);
        assert!(conn1.check_migration_readiness().unwrap().ready);
    }
}
