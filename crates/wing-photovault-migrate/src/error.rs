use serde::Serialize;
use thiserror::Error;

/// Ordered stages of the standalone v10 -> v11 migration pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MigrationStage {
    PreflightPaths,
    SnapshotSource,
    ValidateSource,
    InitializeTarget,
    ConvertDomains,
    VerifyTarget,
    FinalizeAndPublish,
}

impl MigrationStage {
    pub const ALL: [MigrationStage; 7] = [
        Self::PreflightPaths,
        Self::SnapshotSource,
        Self::ValidateSource,
        Self::InitializeTarget,
        Self::ConvertDomains,
        Self::VerifyTarget,
        Self::FinalizeAndPublish,
    ];

    pub const fn step_index(self) -> usize {
        match self {
            Self::PreflightPaths => 1,
            Self::SnapshotSource => 2,
            Self::ValidateSource => 3,
            Self::InitializeTarget => 4,
            Self::ConvertDomains => 5,
            Self::VerifyTarget => 6,
            Self::FinalizeAndPublish => 7,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PreflightPaths => "preflight_paths",
            Self::SnapshotSource => "snapshot_source",
            Self::ValidateSource => "validate_source",
            Self::InitializeTarget => "initialize_target",
            Self::ConvertDomains => "convert_domains",
            Self::VerifyTarget => "verify_target",
            Self::FinalizeAndPublish => "finalize_and_publish",
        }
    }
}

/// Structured location for conversion/validation failures so callers always see
/// the exact table, column, and row ID that could not be converted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RowLocation {
    pub table: String,
    pub column: String,
    pub row_id: String,
}

impl RowLocation {
    pub fn new(
        table: impl Into<String>,
        column: impl Into<String>,
        row_id: impl Into<String>,
    ) -> Self {
        Self {
            table: table.into(),
            column: column.into(),
            row_id: row_id.into(),
        }
    }
}

impl std::fmt::Display for RowLocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{} (row {})", self.table, self.column, self.row_id)
    }
}

/// Progress notification emitted during migration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProgressEvent {
    pub stage: MigrationStage,
    pub step_index: usize,
    pub total_steps: usize,
    pub message: String,
    pub rows_processed: Option<u64>,
    pub rows_total: Option<u64>,
}

/// Detailed failure with the exact stage where migration stopped.
#[derive(Debug, Error)]
#[error("[stage={stage:?}] {kind}")]
pub struct MigrationError {
    pub stage: MigrationStage,
    #[source]
    pub kind: Box<MigrationErrorKind>,
    pub progress_log: Vec<ProgressEvent>,
}

impl MigrationError {
    pub fn new(stage: MigrationStage, kind: MigrationErrorKind) -> Self {
        Self {
            stage,
            kind: Box::new(kind),
            progress_log: Vec::new(),
        }
    }

    pub fn with_progress(mut self, log: Vec<ProgressEvent>) -> Self {
        self.progress_log = log;
        self
    }

    pub fn is_disk_full(&self) -> bool {
        match self.kind.as_ref() {
            MigrationErrorKind::InsufficientSpace { .. } => true,
            MigrationErrorKind::Sqlite(e) => {
                e.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull)
            }
            _ => false,
        }
    }
}

#[derive(Debug, Error)]
pub enum MigrationErrorKind {
    #[error("invalid path or argument: {0}")]
    InvalidPath(String),

    #[error("output path conflict: {0}")]
    OutputConflict(String),

    #[error("insufficient free disk space on output volume: need at least {required_bytes} bytes, available {available_bytes} bytes")]
    InsufficientSpace {
        required_bytes: u64,
        available_bytes: u64,
    },

    #[error("source snapshot is inconsistent or unsafe: {0}")]
    InconsistentSnapshot(String),

    #[error("source database changed during migration: {0}")]
    SourceMutated(String),

    #[error("unsupported or invalid source generation: {0}")]
    UnsupportedSourceSchema(String),

    #[error("unfinished operation(s) in source operation_journal ({count} open row(s), first id={first_id}, state='{first_state}'): recover in v10 before migrating")]
    UnfinishedOperations {
        count: i64,
        first_id: i64,
        first_state: String,
    },

    #[error("unsupported migration domain '{domain}': {reason}")]
    UnsupportedDomain { domain: String, reason: String },

    #[error("unconvertible data at {location}: {reason}")]
    ConversionFailure {
        location: RowLocation,
        reason: String,
    },

    #[error("verification failed in domain '{domain}': {reason}")]
    VerificationFailure { domain: String, reason: String },

    #[error("fault injected at stage '{stage:?}': {reason}")]
    InjectedFault {
        stage: MigrationStage,
        reason: String,
    },

    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("DB layer error: {0}")]
    Db(#[from] wing_photovault_db::DbError),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub type MigrationResult<T> = Result<T, MigrationError>;
