use super::identity::IdentityMatchState;
use super::probe::MountAssessment;
use crate::error::{DbError, DbResult};

/// Operation-scoped storage access policy (Fail Closed), mirroring CLI C2 `StoragePolicy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoragePolicy {
    /// Read-only source (restore source, verify source, backup read).
    /// Permits `read_only`, `external`, `backup`, `sealed`, and `retired` while still
    /// requiring online + valid identity + current `probe_id`.
    ReadSource,
    /// Writable non-backup managed storage (`import`, `trash --put`, restore destination).
    /// Explicit tier allowlist: `inbox`, `hot`, `warm`, `archive`, `quarantine`.
    ManagedWrite,
    /// Writable managed storage including Quarantine and Managed Backup boxes.
    /// Explicit tier allowlist: `inbox`, `hot`, `warm`, `archive`, `backup`, `quarantine`.
    MutableStorage,
    /// Writable Hot/Warm/Archive storage for tier moves (`inbox`, `backup`, `quarantine` excluded).
    TierMove,
    /// Writable Archive storage for archive eviction (`tier == 'archive'` only).
    ArchiveEvict,
    /// Writable non-backup managed storage (`backup_mode == 'none'`) for conflict resolution.
    /// Explicit tier allowlist: `inbox`, `hot`, `warm`, `archive`, `quarantine`.
    ConflictTarget,
    /// Writable, non-sealed Managed Backup destination (`tier == 'backup'`, `backup_mode == 'managed'`).
    BackupWrite,
}

/// Staged identity enforcement policy for migrating unregistered storages to verified identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentityRequirement {
    /// Transitional staged mode: allows `Verified` and `Unregistered` (when `volume_id IS NULL`),
    /// while still strictly rejecting `Unmounted`, `Unobserved`, `Offline`, `Failed`,
    /// `MissingMarker`, and `Mismatch`.
    AllowUnregistered,
    /// Strict final mode: allows ONLY `Verified`. Rejects `Unregistered` and guides registration.
    RequireVerified,
}

/// Pure Fail-Closed authorization check against a freshly assessed mount.
///
/// Enforces:
/// 1. Exact `probe_id` match (rejects unobserved or stale observations from earlier operations).
/// 2. Operation-scoped policy (`read_only`, `external`, `retired`, `tier`, `backup_mode`, `sealed`).
/// 3. Connection & volume identity state against `identity_req`.
pub fn authorize_storage_operation(
    assessment: &MountAssessment,
    expected_probe_id: &str,
    policy: StoragePolicy,
    identity_req: IdentityRequirement,
    sealed: bool,
) -> DbResult<()> {
    let st = &assessment.storage;

    // 1. Operation-scoped policy check (Fail Closed on read_only / external / retired / sealed
    //    and ANY unknown tier, access_mode, or backup_mode).
    let is_managed_access = st.access_mode == "managed";
    let is_known_writable_backup_mode = matches!(st.backup_mode.as_str(), "none" | "managed");
    let allows_mutation = is_managed_access && is_known_writable_backup_mode && !st.retired;

    match policy {
        StoragePolicy::ReadSource => {}
        StoragePolicy::ManagedWrite => {
            let allowed_tier = matches!(
                st.tier.as_str(),
                "inbox" | "hot" | "warm" | "archive" | "quarantine"
            );
            if !allows_mutation || !allowed_tier {
                return Err(DbError::InvalidInput(format!(
                    "refusing managed write on storage '{}' (tier={}, access_mode={}, backup_mode={}, retired={}; Fail Closed)",
                    st.id, st.tier, st.access_mode, st.backup_mode, st.retired
                )));
            }
        }
        StoragePolicy::MutableStorage => {
            let allowed_tier = matches!(
                st.tier.as_str(),
                "inbox" | "hot" | "warm" | "archive" | "backup" | "quarantine"
            );
            if !allows_mutation || !allowed_tier {
                return Err(DbError::InvalidInput(format!(
                    "refusing mutation on protected/retired/unknown storage '{}' (tier={}, access_mode={}, backup_mode={}, retired={}; Fail Closed)",
                    st.id, st.tier, st.access_mode, st.backup_mode, st.retired
                )));
            }
        }
        StoragePolicy::TierMove => {
            let allowed_tier = matches!(st.tier.as_str(), "hot" | "warm" | "archive");
            if !allows_mutation || !allowed_tier {
                return Err(DbError::InvalidInput(format!(
                    "refusing tier move on storage '{}' (tier={}, access_mode={}, backup_mode={}, retired={}; Fail Closed)",
                    st.id, st.tier, st.access_mode, st.backup_mode, st.retired
                )));
            }
        }
        StoragePolicy::ArchiveEvict => {
            if st.tier != "archive" || !allows_mutation {
                return Err(DbError::InvalidInput(format!(
                    "refusing archive eviction on storage '{}' (tier={}, access_mode={}, backup_mode={}, retired={}; Fail Closed)",
                    st.id, st.tier, st.access_mode, st.backup_mode, st.retired
                )));
            }
        }
        StoragePolicy::ConflictTarget => {
            let allowed_tier = matches!(
                st.tier.as_str(),
                "inbox" | "hot" | "warm" | "archive" | "quarantine"
            );
            if !allows_mutation || !allowed_tier || st.backup_mode != "none" {
                return Err(DbError::InvalidInput(format!(
                    "refusing conflict resolution write on storage '{}' (tier={}, access_mode={}, backup_mode={}, retired={}; Fail Closed)",
                    st.id, st.tier, st.access_mode, st.backup_mode, st.retired
                )));
            }
        }
        StoragePolicy::BackupWrite => {
            if sealed {
                return Err(DbError::InvalidInput(format!(
                    "refusing backup write to sealed storage '{}' (Fail Closed)",
                    st.id
                )));
            }
            if !allows_mutation || st.tier != "backup" || st.backup_mode != "managed" {
                return Err(DbError::InvalidInput(format!(
                    "refusing backup write to storage '{}' (tier={}, access_mode={}, backup_mode={}, retired={}; Fail Closed)",
                    st.id, st.tier, st.access_mode, st.backup_mode, st.retired
                )));
            }
        }
    }

    // 2. Reject stale or missing probe_id before trusting observation state.
    if assessment.probe_id.as_deref() != Some(expected_probe_id) {
        return Err(DbError::InvalidInput(format!(
            "storage '{}' on host '{}' has no matching live probe (expected probe_id '{}', got {:?}; Fail Closed)",
            st.id, assessment.host_id, expected_probe_id, assessment.probe_id
        )));
    }

    // 3. Connection & volume identity verification.
    match &assessment.match_state {
        IdentityMatchState::Verified { .. } => Ok(()),
        IdentityMatchState::Unregistered { .. } => match identity_req {
            IdentityRequirement::AllowUnregistered => Ok(()),
            IdentityRequirement::RequireVerified => Err(DbError::InvalidInput(format!(
                "storage '{}' has no registered volume_id (Unregistered); register its .wing-volume-id before strict write operations (Fail Closed)",
                st.id
            ))),
        },
        IdentityMatchState::Unmounted => Err(DbError::InvalidInput(format!(
            "storage '{}' has no mount registered for host '{}' (Fail Closed)",
            st.id, assessment.host_id
        ))),
        IdentityMatchState::Unobserved => Err(DbError::InvalidInput(format!(
            "storage '{}' on host '{}' is unobserved; run a live probe first (Fail Closed)",
            st.id, assessment.host_id
        ))),
        IdentityMatchState::Offline => Err(DbError::InvalidInput(format!(
            "storage '{}' on host '{}' is offline/inaccessible (Fail Closed)",
            st.id, assessment.host_id
        ))),
        IdentityMatchState::Failed => Err(DbError::InvalidInput(format!(
            "storage '{}' on host '{}' probe failed (Fail Closed)",
            st.id, assessment.host_id
        ))),
        IdentityMatchState::MissingMarker { expected_id } => Err(DbError::InvalidInput(format!(
            "storage '{}' on host '{}' is missing .wing-volume-id marker (expected '{}'; Fail Closed)",
            st.id, assessment.host_id, expected_id
        ))),
        IdentityMatchState::Mismatch {
            expected_id,
            detected_id,
        } => Err(DbError::InvalidInput(format!(
            "storage '{}' on host '{}' volume_id mismatch (expected '{}', detected '{}'; Fail Closed)",
            st.id, assessment.host_id, expected_id, detected_id
        ))),
    }
}
