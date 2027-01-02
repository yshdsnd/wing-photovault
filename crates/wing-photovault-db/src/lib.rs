#![forbid(unsafe_code)]

mod database;
pub mod error;
pub mod jobs;
pub mod model;
mod repo;
pub use database::Database;
pub use jobs::{
    ControlRequest, JobAttempt, JobFilter, JobPriority, JobProgressUpdate, JobRecord,
    JobResourceSpec, JobState, JobsDatabase, NewJobInput, PauseReason, ResourceKind, ResumePolicy,
    SchedulableJob, ScheduleRunRecord, ScheduleTriggerInput, ScheduleTriggerOutcome,
};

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
    MissingStatus, NormalizeLensesReport, PairReport, PruneMissingFilter, PruneMissingReport,
    QuarantineRecordInput, QuarantineRecordRow, ReconcileOutcome, Relocation, RestoreCommitMode,
    ScanRunSummary,
    SeedBenchmarkReport, SidecarConflict, SidecarLinkReport, StatsFilter, StatsReport,
    StatusReport, StorageCoverageReport, StorageCoverageSegment, StorageCoverageStorage,
    StorageStatsRow, StorageVerifyStaleness, SyncBackupCandidateRow, TrashRecordInput,
    TrashRecordRow, TrashSummary, UnlinkAffectedFile, UnlinkDerivativePlan, UnlinkDerivativeResult,
    UpsertFileInput, VaultRestoreDest, VerifyCandidateRow, YearStatsRow,
};
pub use repo::*;
