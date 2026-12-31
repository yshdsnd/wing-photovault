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

mod diagnostics;
mod execute;
mod observe;
mod plan;
mod precheck;

#[cfg(test)]
use std::fs;
#[cfg(test)]
use std::path::PathBuf;

#[cfg(test)]
use rusqlite::params;
use serde::Serialize;
use wing_photovault_core::model::HashAlgorithm;

use crate::database::{Database, FileIdentity};
use crate::error::DbResult;
#[cfg(test)]
use crate::model::{JournalOpType, JournalState};
#[cfg(test)]
use crate::repo::file_ops::split_rel_path_parts;
use crate::repo::journal::JournalConsistencyReport;
#[cfg(test)]
use crate::repo::retention::RetentionKind;
use crate::repo::storage::IdentityRequirement;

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
    /// When set, restrict recovery strictly to open journal entries matching this `op_group_id`.
    pub op_group_id: Option<&'a str>,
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
            op_group_id: None,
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
pub(super) enum PlannedDecision {
    FinalizeMoveCommit,
    FinalizeCopyCommit,
    RollBack { reason: String },
    ResolveSuperseded { reason: String },
    Hold { reason: String },
}

pub(super) fn parse_hash_algo(raw: Option<&str>) -> Option<HashAlgorithm> {
    match raw?.trim().to_ascii_lowercase().as_str() {
        "blake3" => Some(HashAlgorithm::Blake3),
        "sha256" => Some(HashAlgorithm::Sha256),
        _ => None,
    }
}

impl Database {
    /// Check for unresolved operations and inconsistent journal records.
    ///
    /// - `ready` is `true` ONLY when there are 0 open operations, 0 pending rows,
    ///   0 consistency discrepancies, and 0 history/pending reference mismatches.
    /// - `failed_journal_count` is reported separately for operator review and does NOT
    ///   get automatically cleared or resumed.
    pub fn check_journal_health(&self) -> DbResult<JournalHealthReport> {
        diagnostics::check_journal_health(self)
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
        execute::recover_journal_inner(self, req, before_apply_entry, force_missing_file_identity)
    }
}

#[cfg(test)]
mod tests;
