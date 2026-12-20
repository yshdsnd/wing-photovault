//! D9: Catalog separated retention entities (`retained`) and immutable retention history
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

mod delete;
mod guards;
mod history;
mod observe;
mod put;
mod restore;
mod to_trash;
mod types;

use std::path::Path;

pub(crate) use guards::{
    ensure_path_not_reserved_by_retained, ensure_physical_path_not_aliased_to_retained,
    rel_paths_case_eq,
};
pub(crate) use history::{close_retention_event_in_tx, insert_retention_and_entity_in_tx};
pub use types::{
    ActiveRetentionRow, DeleteRetainedOutcome, DeleteRetainedRequest, PutToRetentionOutcome,
    PutToRetentionRequest, QuarantineToTrashOutcome, QuarantineToTrashRequest,
    RestoreConflictChoice, RestoreConflictReason, RestoreRetainedOutcome, RestoreRetainedRequest,
    RetentionEntityStatus, RetentionHistoryRow, RetentionKind, RetentionObservation,
    RetentionObservationReport, RetentionOutcome,
};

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

#[cfg(test)]
mod tests;
