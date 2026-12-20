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

mod backup;
mod candidates;
mod move_file;
mod source;
mod verify;

use std::path::Path;

pub use backup::{BackupFileOutcome, BackupFileRequest};
pub use candidates::{BackupCandidateRow, StorageVerifyCandidateRow};
pub use move_file::{MoveFileOutcome, MoveFileRequest};
pub use verify::{VerifyAnomaly, VerifyReport, VerifyStorageRequest};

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

#[cfg(test)]
mod tests;
