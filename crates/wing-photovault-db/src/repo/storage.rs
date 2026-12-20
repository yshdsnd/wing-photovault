//! D3a: Catalog internal integer `storage_key`, host-scoped mount observation
//! (`mount_probe`), volume identity registration/re-registration, and Fail-Closed
//! operation-scoped authorization.
//!
//! Design contract: `docs/development/schema-v11.md` §D3a・D8 and `docs/development/benchmarks/b8-storage.md`.

mod config;
mod identity;
mod mount;
mod path;
mod policy;
mod probe;

use wing_photovault_core::config::StorageConfig;
use wing_photovault_core::model::StorageStatus;

use crate::error::{DbError, DbResult};
use crate::Database;

pub(super) use config::{lookup_storage_key, require_storage_key};
pub use config::{LegacyLocationRow, StorageConfigRow};
pub use identity::IdentityMatchState;
pub use mount::StorageMountRow;
pub(crate) use path::{
    ensure_path_contained_in_root, is_symlink_or_reparse, validate_safe_rel_path,
};
pub use policy::{authorize_storage_operation, IdentityRequirement, StoragePolicy};
pub use probe::{
    execute_fs_probe, MountAssessment, ProbeContext, ProbeObservation, ProbeRecordOutcome,
    ProbeState,
};

/// Validate a canonical identifier (`storage_id`, `host_id`) WITHOUT silently trimming.
/// Rejects empty strings, leading/trailing whitespace, and control characters so
/// `" disk "` can never alias or overwrite `"disk"`.
fn validate_exact_identifier<'a>(label: &str, raw: &'a str) -> DbResult<&'a str> {
    if raw.is_empty() {
        return Err(DbError::InvalidInput(format!("{label} must not be empty")));
    }
    if raw.trim() != raw {
        return Err(DbError::InvalidInput(format!(
            "{label} '{raw}' must not have leading or trailing whitespace"
        )));
    }
    if raw.chars().any(|c| c.is_control()) {
        return Err(DbError::InvalidInput(format!(
            "{label} '{raw}' must not contain control characters"
        )));
    }
    Ok(raw)
}

impl Database {
    pub fn upsert_storage(
        &self,
        s: &StorageConfig,
        host: &str,
        status: StorageStatus,
    ) -> DbResult<()> {
        self.upsert_storage_config(s, status == StorageStatus::Retired)?;
        self.upsert_storage_mount(&s.id, host, &s.root)?;
        if status != StorageStatus::Retired {
            self.probe_mount_live(&s.id, host, false)?;
        }
        Ok(())
    }

    /// Perform a fresh live probe right before an operation and enforce Fail-Closed
    /// authorization (`policy` + `identity_req` + `probe_id` + `sealed`).
    ///
    /// When `dry_run` is `true`, performs ZERO DB writes.
    pub fn verify_live_for_operation(
        &self,
        storage_id: &str,
        host_id: &str,
        policy: StoragePolicy,
        identity_req: IdentityRequirement,
        sealed: bool,
        dry_run: bool,
    ) -> DbResult<MountAssessment> {
        let assessment = self.probe_mount_live(storage_id, host_id, dry_run)?;
        let probe_id = assessment.probe_id.as_deref().unwrap_or("");
        authorize_storage_operation(&assessment, probe_id, policy, identity_req, sealed)?;
        Ok(assessment)
    }
}

#[cfg(test)]
mod tests;
