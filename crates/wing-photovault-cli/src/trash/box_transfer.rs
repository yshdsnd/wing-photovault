use std::path::Path;

use anyhow::{Context, Result};
use wing_photovault_core::copy::{verified_copy_file, CopyStatus};
use wing_photovault_core::model::HashAlgorithm;

/// Move `src` to `dst` using O(1) same-volume `fs::rename` first, falling back to hash-verified
/// copy + source removal when crossing volumes. Never overwrites an existing file at `dst`.
pub(crate) fn move_file_to_hidden_box(
    src: &Path,
    dst: &Path,
    algo: HashAlgorithm,
    expected_hash: &str,
    dry_run: bool,
) -> Result<()> {
    if dst.exists() {
        anyhow::bail!(
            "destination already exists (Fail Closed: refusing overwrite): {}",
            dst.display()
        );
    }
    if dry_run {
        return Ok(());
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    match std::fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(rename_err) => {
            // Cross-volume fallback: hash-verified copy first, delete source ONLY after verification.
            let expected_opt = if expected_hash.is_empty() {
                None
            } else {
                Some(expected_hash)
            };
            let copy_res = verified_copy_file(src, dst, algo, expected_opt, false);
            match copy_res.status {
                CopyStatus::Copied | CopyStatus::SkippedIdentical => {
                    std::fs::remove_file(src).with_context(|| {
                        format!(
                            "cross-volume copy succeeded (rename error: {rename_err}) but failed to remove source {}",
                            src.display()
                        )
                    })?;
                    Ok(())
                }
                _ => {
                    let detail = copy_res
                        .detail
                        .unwrap_or_else(|| format!("rename failed ({rename_err}) and verified copy failed"));
                    anyhow::bail!("{detail}");
                }
            }
        }
    }
}
