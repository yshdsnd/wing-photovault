use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use wing_photovault_core::model::{ExtractedMetadata, FileRole, HashAlgorithm, MediaKind};

mod backup;
mod boxes;
mod derivatives;
mod find;
mod journal;
mod scan;
mod stats;
pub use backup::{
    BackupCopyLocation, ConflictFileDetail, StorageVerifyStaleness, SyncBackupCandidateRow,
    VerifyCandidateRow,
};
pub use boxes::{
    QuarantineRecordInput, QuarantineRecordRow, RestoreCommitMode, TrashRecordInput,
    TrashRecordRow, TrashSummary, VaultRestoreDest,
};
pub use derivatives::{
    DerivativeAmbiguousRow, DerivativeConfidence, DerivativeLinkOptions, DerivativeLinkReport,
    DerivativeMatchRow, UnlinkAffectedFile, UnlinkDerivativePlan, UnlinkDerivativeResult,
};
pub use find::{
    extract_event_folder, summarize_move_folders, CopyCandidateRow, DeleteCandidateRow, FindCursor,
    FindFilter, FindPage, FindRow, MoveCandidateRow, MoveFolderSummary, PruneMissingFilter,
    MissingSample, MissingStatus, PruneMissingReport,
};
pub use journal::{JournalEntryInput, JournalFilter, JournalOpType, JournalRow, JournalState};
pub use scan::{
    ExistingFileSig, PairReport, ReconcileOutcome, Relocation, ScanRunSummary, SidecarConflict,
    SidecarLinkReport, UpsertFileInput,
};
pub use stats::{
    BucketCount, CameraCropSummary, DuplicateFileRow, DuplicateFilter, DuplicateGroup,
    DuplicateReport, Focal35DistributionReport, FocalBucketRow, FocalDistributionReport,
    FocalExactRow, GearHistoryReport, GearTimelineRow, StatsFilter, StatsReport, StatusReport,
    StorageCoverageReport, StorageCoverageSegment, StorageCoverageStorage, StorageStatsRow,
    YearStatsRow,
};
#[derive(Debug, Clone, Serialize)]
pub struct FileCopyLocation {
    pub file_id: i64,
    pub storage_id: String,
    pub rel_path: String,
    pub role: String,
    pub presence: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileDetailRow {
    pub file_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hash_algo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hash_hex: Option<String>,
    pub mtime_ns: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_verified_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<i64>,
    pub copies: Vec<FileCopyLocation>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LensAliasChange {
    pub raw_lens: String,
    pub previous_lens: Option<String>,
    pub normalized_lens: Option<String>,
    pub assets_affected: u64,
    pub contents_affected: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct NormalizeLensesReport {
    pub dry_run: bool,
    pub aliases_configured: usize,
    pub assets_updated: u64,
    pub contents_updated: u64,
    pub changes: Vec<LensAliasChange>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SeedBenchmarkReport {
    pub files_created: u64,
    pub assets_created: u64,
    pub contents_created: u64,
}
