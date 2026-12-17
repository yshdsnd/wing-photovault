#![forbid(unsafe_code)]

pub mod error;
#[cfg(any(test, feature = "legacy-benchmarks"))]
pub mod migrations;
pub mod repo;
pub mod v11;

pub use error::{DbError, DbResult};
pub use repo::{
    compile_path_regex, extract_event_folder, matches_rel_path_filter,
    matches_rel_path_filter_with_regex, summarize_move_folders, BackupCopyLocation, BucketCount,
    CameraCropSummary,
    ConflictFileDetail, CopyCandidateRow,
    Catalog as Database, DeleteCandidateRow, DerivativeAmbiguousRow, DerivativeConfidence,
    DerivativeLinkOptions,
    DerivativeLinkReport, DerivativeMatchRow, DuplicateFileRow, DuplicateFilter, DuplicateGroup,
    DuplicateReport, ExistingFileSig, FileCopyLocation, FileDetailRow, FindCursor, FindFilter,
    FindPage, FindRow,
    Focal35DistributionReport, FocalBucketRow, FocalDistributionReport, FocalExactRow,
    GearHistoryReport, GearTimelineRow, JournalEntryInput, JournalFilter, JournalOpType,
    JournalRow, JournalState,
    LensAliasChange, MoveCandidateRow, MoveFolderSummary, NormalizeLensesReport, PairReport,
    PruneMissingFilter, PruneMissingReport,
    QuarantineRecordInput, QuarantineRecordRow, RestoreCommitMode,
    ScanRunSummary, SeedBenchmarkReport, SidecarConflict, SidecarLinkReport, StatsFilter,
    StatsReport, StatusReport, StorageCoverageReport, StorageCoverageSegment,
    StorageCoverageStorage, StorageStatsRow, SyncBackupCandidateRow, TrashRecordInput,
    TrashRecordRow, TrashSummary, UnlinkAffectedFile, UnlinkDerivativePlan,
    UnlinkDerivativeResult, UpsertFileInput,
    VaultRestoreDest, VerifyCandidateRow, YearStatsRow,
};
