use serde::Serialize;
use wing_photovault_core::model::HashAlgorithm;

use crate::repo::storage::IdentityRequirement;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CatalogDestPlan {
    Unregistered,
    Placeholder { file_id: i64 },
}
