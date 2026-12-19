#![forbid(unsafe_code)]

pub mod error;
pub mod model;
pub mod repo;
pub mod v11;

pub use error::{DbError, DbResult};
pub use model::{
    extract_event_folder, summarize_move_folders, BackupCopyLocation, BucketCount,
    CameraCropSummary, ConflictFileDetail, CopyCandidateRow, DeleteCandidateRow,
    DerivativeAmbiguousRow, DerivativeConfidence, DerivativeLinkOptions, DerivativeLinkReport,
    DerivativeMatchRow, DuplicateFileRow, DuplicateFilter, DuplicateGroup, DuplicateReport,
    ExistingFileSig, FileCopyLocation, FileDetailRow, FindCursor, FindFilter, FindPage, FindRow,
    Focal35DistributionReport, FocalBucketRow, FocalDistributionReport, FocalExactRow,
    GearHistoryReport, GearTimelineRow, JournalEntryInput, JournalFilter, JournalOpType,
    JournalRow, JournalState, LensAliasChange, MoveCandidateRow, MoveFolderSummary,
    NormalizeLensesReport, PairReport, PruneMissingFilter, PruneMissingReport,
    QuarantineRecordInput, QuarantineRecordRow, RestoreCommitMode, ScanRunSummary,
    SeedBenchmarkReport, SidecarConflict, SidecarLinkReport, StatsFilter, StatsReport,
    StatusReport, StorageCoverageReport, StorageCoverageSegment, StorageCoverageStorage,
    StorageStatsRow, SyncBackupCandidateRow, TrashRecordInput, TrashRecordRow, TrashSummary,
    UnlinkAffectedFile, UnlinkDerivativePlan, UnlinkDerivativeResult, UpsertFileInput,
    VaultRestoreDest, VerifyCandidateRow, YearStatsRow,
};
pub use repo::{
    compile_path_regex, matches_rel_path_filter, matches_rel_path_filter_with_regex,
    Catalog as Database,
};
