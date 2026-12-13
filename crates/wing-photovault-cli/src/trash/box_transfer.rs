//! Shared physical file transfer procedures and result contracts for hidden boxes
//! (quarantine / trash) and box restore operations.
//!
//! # Commit & Recovery Contracts by Operation
//!
//! 1. **Box moves & trash restore** (`move_file_to_hidden_box` / `transfer_to_hidden_box`):
//!    - Existing destination policy: [`ExistingDestPolicy::RefuseExisting`] (Fail Closed).
//!    - Order: Journal `Planned` -> physical move (same-volume `fs::rename`, or cross-volume
//!      `verified_copy_file` + distinct-file check + source removal) -> DB commit (`Committed`).
//!    - Recovery: if DB commit fails after physical move, the destination file is already intact
//!      and the `Planned` journal row allows `wingpv journal --recover` to reconcile it.
//!      If cross-volume source removal fails, the transfer returns an error (Fail Closed).
//!
//! 2. **Quarantine restore** (`prepare_verified_copy_restore` + DB commit + `remove_box_source_after_commit`):
//!    - Existing destination policy: [`ExistingDestPolicy::AllowIdenticalDifferentFile`]
//!      (reuses an existing distinct file with identical verified hash; refuses self-copy or
//!      different content).
//!    - Order: self-copy check -> Journal `Planned` -> `verified_copy_file` -> distinct-file
//!      re-check -> Journal `Verified` -> DB commit (`Committed`) -> source removal.
//!    - Recovery: if DB commit fails, the quarantined source is NOT removed. If source removal
//!      fails after DB commit, [`SourceRemoval::Retained`] is returned so the caller reports
//!      "restored, but quarantined source remained on disk" instead of silently ignoring it.

use std::path::Path;

use anyhow::{Context, Result};
use wing_photovault_core::copy::{verified_copy_file, CopyStatus};
use wing_photovault_core::model::HashAlgorithm;

use crate::storage_guard::paths_refer_to_same_file;

/// Policy for handling an already-existing destination path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExistingDestPolicy {
    /// Fail Closed if any file already exists at `dst` (box moves and trash restore).
    RefuseExisting,
    /// Allow an existing file at `dst` ONLY when it is a distinct file with identical verified
    /// content (`CopyStatus::SkippedIdentical`); refuse different content or self-copy.
    #[allow(dead_code)]
    AllowIdenticalDifferentFile,
}

/// How the destination file was placed or verified on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TransferMethod {
    /// Dry-run preview only (no filesystem mutation performed).
    DryRunPreview,
    /// Same-volume O(1) atomic `fs::rename` (source moved in-place).
    Renamed,
    /// Hash-verified copy into destination (cross-volume fallback or copy-first restore).
    VerifiedCopy,
    /// Destination already held a distinct file with identical verified content.
    ReusedIdenticalDest,
}

/// Outcome of removing the source file after destination verification / DB commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SourceRemoval {
    /// Dry-run: source was not touched.
    NotAttemptedDryRun,
    /// Source was moved atomically by `fs::rename`.
    MovedByRename,
    /// Source file was removed after verified copy / DB commit.
    Removed,
    /// Destination was verified (and DB committed when applicable), but removing the source
    /// file failed. The source remains on disk and must be surfaced to the user.
    Retained(String),
}

/// Explicit outcome of a box transfer or restore operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BoxTransferOutcome {
    pub(crate) method: TransferMethod,
    pub(crate) source_removal: SourceRemoval,
}

/// Reject self-copy / self-move where `src` and `dst` resolve to the same physical file.
pub(crate) fn ensure_distinct_source_and_dest(src: &Path, dst: &Path) -> Result<()> {
    if paths_refer_to_same_file(src, dst) {
        anyhow::bail!(
            "refusing to transfer file onto itself ({}; Fail Closed)",
            dst.display()
        );
    }
    Ok(())
}

/// Move `src` to `dst` using O(1) same-volume `fs::rename` first, falling back to hash-verified
/// copy + source removal when crossing volumes.
///
/// Always refuses self-move (`src == dst`) and existing destination files (Fail Closed).
pub(crate) fn transfer_to_hidden_box(
    src: &Path,
    dst: &Path,
    algo: HashAlgorithm,
    expected_hash: &str,
    policy: ExistingDestPolicy,
    dry_run: bool,
) -> Result<BoxTransferOutcome> {
    ensure_distinct_source_and_dest(src, dst)?;

    if matches!(policy, ExistingDestPolicy::RefuseExisting) && dst.exists() {
        anyhow::bail!(
            "destination already exists (Fail Closed: refusing overwrite): {}",
            dst.display()
        );
    }

    if dry_run {
        if matches!(policy, ExistingDestPolicy::AllowIdenticalDifferentFile) {
            let _ = prepare_verified_copy_restore(src, dst, algo, expected_hash, true)?;
        }
        return Ok(BoxTransferOutcome {
            method: TransferMethod::DryRunPreview,
            source_removal: SourceRemoval::NotAttemptedDryRun,
        });
    }

    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }

    if matches!(policy, ExistingDestPolicy::RefuseExisting) {
        if let Ok(()) = std::fs::rename(src, dst) {
            return Ok(BoxTransferOutcome {
                method: TransferMethod::Renamed,
                source_removal: SourceRemoval::MovedByRename,
            });
        }
    }

    // Cross-volume fallback (or AllowIdenticalDifferentFile): hash-verified copy first,
    // delete source ONLY after confirming destination is a distinct verified file.
    let method = prepare_verified_copy_restore(src, dst, algo, expected_hash, false)?;
    match remove_box_source_after_commit(src, dst) {
        SourceRemoval::Removed => Ok(BoxTransferOutcome {
            method,
            source_removal: SourceRemoval::Removed,
        }),
        SourceRemoval::Retained(err) => {
            anyhow::bail!(
                "verified copy succeeded ({method:?}) but failed to remove source {}: {err}",
                src.display()
            );
        }
        other => Ok(BoxTransferOutcome {
            method,
            source_removal: other,
        }),
    }
}

/// Compatibility wrapper for hidden-box moves and trash restore (refuses existing destination).
pub(crate) fn move_file_to_hidden_box(
    src: &Path,
    dst: &Path,
    algo: HashAlgorithm,
    expected_hash: &str,
    dry_run: bool,
) -> Result<BoxTransferOutcome> {
    transfer_to_hidden_box(
        src,
        dst,
        algo,
        expected_hash,
        ExistingDestPolicy::RefuseExisting,
        dry_run,
    )
}

/// Stage 1 of copy-first box restore (e.g. `quarantine --restore`):
/// verifies that `src` and `dst` are distinct, performs `verified_copy_file` (or dry-run check),
/// and confirms `dst` is a distinct existing file on disk before the caller commits DB state.
///
/// Never removes `src`, so if a subsequent DB commit fails the source remains safely intact.
pub(crate) fn prepare_verified_copy_restore(
    src: &Path,
    dst: &Path,
    algo: HashAlgorithm,
    expected_hash: &str,
    dry_run: bool,
) -> Result<TransferMethod> {
    ensure_distinct_source_and_dest(src, dst)?;

    let expected_opt = if expected_hash.is_empty() {
        None
    } else {
        Some(expected_hash)
    };
    let copy_res = verified_copy_file(src, dst, algo, expected_opt, dry_run);

    if dry_run {
        return match copy_res.status {
            CopyStatus::WouldCopy | CopyStatus::SkippedIdentical => {
                Ok(TransferMethod::DryRunPreview)
            }
            CopyStatus::ConflictDifferentContent
            | CopyStatus::MissingSource
            | CopyStatus::Failed
            | CopyStatus::Copied => {
                let detail = copy_res
                    .detail
                    .unwrap_or_else(|| format!("dry-run restore check failed ({:?})", copy_res.status));
                anyhow::bail!("{detail}");
            }
        };
    }

    match copy_res.status {
        CopyStatus::Copied | CopyStatus::SkippedIdentical => {
            // Double-check safety invariant before allowing caller to commit & remove source:
            // destination MUST be a distinct existing regular file on disk.
            if paths_refer_to_same_file(src, dst) || !dst.is_file() {
                anyhow::bail!(
                    "refusing to remove box source: destination is not a distinct verified file (Fail Closed)"
                );
            }
            let method = if copy_res.status == CopyStatus::SkippedIdentical {
                TransferMethod::ReusedIdenticalDest
            } else {
                TransferMethod::VerifiedCopy
            };
            Ok(method)
        }
        CopyStatus::ConflictDifferentContent
        | CopyStatus::MissingSource
        | CopyStatus::Failed
        | CopyStatus::WouldCopy => {
            let detail = copy_res
                .detail
                .unwrap_or_else(|| format!("verified copy failed ({:?})", copy_res.status));
            anyhow::bail!("{detail}");
        }
    }
}

/// Stage 2 of copy-first box restore (called ONLY after DB commit succeeds):
/// removes `src` after re-checking that `dst` is a distinct existing file.
/// Returns [`SourceRemoval::Retained`] rather than erroring so callers can report that
/// restore succeeded while the old box file remained on disk.
pub(crate) fn remove_box_source_after_commit(src: &Path, dst: &Path) -> SourceRemoval {
    if paths_refer_to_same_file(src, dst) || !dst.is_file() {
        return SourceRemoval::Retained(
            "destination is not a distinct existing file; refused to delete source (Fail Closed)"
                .to_string(),
        );
    }
    match std::fs::remove_file(src) {
        Ok(()) => SourceRemoval::Removed,
        Err(err) => SourceRemoval::Retained(err.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wing_photovault_core::hashing::hash_file;

    #[test]
    fn self_transfer_is_refused_fail_closed_for_both_move_and_restore() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("photo.jpg");
        std::fs::write(&file, b"image-bytes").unwrap();
        let hash = hash_file(&file, HashAlgorithm::Blake3, false).unwrap().hash_hex;

        // Direct self-path and aliased `sub/../photo.jpg` must both be refused
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        let aliased = dir.path().join("sub").join("..").join("photo.jpg");

        assert!(move_file_to_hidden_box(&file, &file, HashAlgorithm::Blake3, &hash, false).is_err());
        assert!(move_file_to_hidden_box(&file, &aliased, HashAlgorithm::Blake3, &hash, false).is_err());
        assert!(prepare_verified_copy_restore(&file, &aliased, HashAlgorithm::Blake3, &hash, false).is_err());
        assert!(prepare_verified_copy_restore(&file, &aliased, HashAlgorithm::Blake3, &hash, true).is_err());

        // Stage 2 must also refuse to delete source if dst resolves to src
        assert!(matches!(
            remove_box_source_after_commit(&file, &aliased),
            SourceRemoval::Retained(_)
        ));
        assert!(file.exists(), "source file must never be deleted on self-target");
    }

    #[test]
    fn existing_destination_policies_distinguish_identical_vs_different_content() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.jpg");
        let dst_same = dir.path().join("dst_same.jpg");
        let dst_diff = dir.path().join("dst_diff.jpg");
        std::fs::write(&src, b"identical-content").unwrap();
        std::fs::write(&dst_same, b"identical-content").unwrap();
        std::fs::write(&dst_diff, b"different-content").unwrap();
        let hash = hash_file(&src, HashAlgorithm::Blake3, false).unwrap().hash_hex;

        // RefuseExisting rejects even identical content
        assert!(
            move_file_to_hidden_box(&src, &dst_same, HashAlgorithm::Blake3, &hash, false).is_err()
        );
        assert!(
            move_file_to_hidden_box(&src, &dst_diff, HashAlgorithm::Blake3, &hash, false).is_err()
        );

        // Copy-first restore rejects different content, reuses identical distinct file
        assert!(
            prepare_verified_copy_restore(&src, &dst_diff, HashAlgorithm::Blake3, &hash, false)
                .is_err()
        );
        assert_eq!(
            prepare_verified_copy_restore(&src, &dst_same, HashAlgorithm::Blake3, &hash, false)
                .unwrap(),
            TransferMethod::ReusedIdenticalDest
        );
        // Source is still intact until caller commits DB and invokes stage 2
        assert!(src.exists());
        assert_eq!(
            remove_box_source_after_commit(&src, &dst_same),
            SourceRemoval::Removed
        );
        assert!(!src.exists());
        assert!(dst_same.exists());
    }

    #[test]
    fn dry_run_purity_same_volume_rename_and_retained_source_reporting() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("orig.jpg");
        let dst = dir.path().join("box").join("orig.jpg");
        std::fs::write(&src, b"payload-123").unwrap();
        let hash = hash_file(&src, HashAlgorithm::Blake3, false).unwrap().hash_hex;

        // Dry-run does not create dst or delete src
        let dry = move_file_to_hidden_box(&src, &dst, HashAlgorithm::Blake3, &hash, true).unwrap();
        assert_eq!(dry.method, TransferMethod::DryRunPreview);
        assert_eq!(dry.source_removal, SourceRemoval::NotAttemptedDryRun);
        assert!(src.exists());
        assert!(!dst.exists());

        // Real move on same volume uses atomic rename
        let moved = move_file_to_hidden_box(&src, &dst, HashAlgorithm::Blake3, &hash, false).unwrap();
        assert_eq!(moved.method, TransferMethod::Renamed);
        assert_eq!(moved.source_removal, SourceRemoval::MovedByRename);
        assert!(!src.exists());
        assert!(dst.exists());

        // Copy-first restore + simulated source removal failure (missing src or non-existent dst)
        let restored = dir.path().join("restored.jpg");
        let method =
            prepare_verified_copy_restore(&dst, &restored, HashAlgorithm::Blake3, &hash, false)
                .unwrap();
        assert_eq!(method, TransferMethod::VerifiedCopy);
        assert!(dst.exists(), "source remains intact if DB commit fails");
        assert!(restored.exists());

        // If dst disappears before stage 2, source removal refuses and returns Retained
        let missing_dst = dir.path().join("missing_dst.jpg");
        assert!(matches!(
            remove_box_source_after_commit(&dst, &missing_dst),
            SourceRemoval::Retained(_)
        ));
        assert!(dst.exists());
    }
}
