use std::fmt;

use super::*;

/// Known `operation_journal.op_type` values written by WING PhotoVault.
///
/// Stored as lowercase snake_case strings in SQLite to preserve existing DB and JSON contracts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JournalOpType {
    Backup,
    BackupRestore,
    #[serde(alias = "ingest")]
    Import,
    Move,
    ArchiveEvict,
    Copy,
    Verify,
    Quarantine,
    Restore,
    TrashPut,
    TrashRestore,
    TrashDelete,
    QuarantineToTrash,
    TrashToQuarantine,
    ResolveConflict,
    ConflictQuarantine,
    ConflictTrash,
    UnlinkDerivative,
}

impl JournalOpType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Backup => "backup",
            Self::BackupRestore => "backup_restore",
            Self::Import => "import",
            Self::Move => "move",
            Self::ArchiveEvict => "archive_evict",
            Self::Copy => "copy",
            Self::Verify => "verify",
            Self::Quarantine => "quarantine",
            Self::Restore => "restore",
            Self::TrashPut => "trash_put",
            Self::TrashRestore => "trash_restore",
            Self::TrashDelete => "trash_delete",
            Self::QuarantineToTrash => "quarantine_to_trash",
            Self::TrashToQuarantine => "trash_to_quarantine",
            Self::ResolveConflict => "resolve_conflict",
            Self::ConflictQuarantine => "conflict_quarantine",
            Self::ConflictTrash => "conflict_trash",
            Self::UnlinkDerivative => "unlink_derivative",
        }
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "backup" => Some(Self::Backup),
            "backup_restore" => Some(Self::BackupRestore),
            "import" | "ingest" => Some(Self::Import),
            "move" => Some(Self::Move),
            "archive_evict" => Some(Self::ArchiveEvict),
            "copy" => Some(Self::Copy),
            "verify" => Some(Self::Verify),
            "quarantine" => Some(Self::Quarantine),
            "restore" => Some(Self::Restore),
            "trash_put" => Some(Self::TrashPut),
            "trash_restore" => Some(Self::TrashRestore),
            "trash_delete" => Some(Self::TrashDelete),
            "quarantine_to_trash" => Some(Self::QuarantineToTrash),
            "trash_to_quarantine" => Some(Self::TrashToQuarantine),
            "resolve_conflict" => Some(Self::ResolveConflict),
            "conflict_quarantine" => Some(Self::ConflictQuarantine),
            "conflict_trash" => Some(Self::ConflictTrash),
            "unlink_derivative" => Some(Self::UnlinkDerivative),
            _ => None,
        }
    }
}

impl fmt::Display for JournalOpType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Known `operation_journal.state` values written by WING PhotoVault.
///
/// Stored as lowercase snake_case strings in SQLite to preserve existing DB and JSON contracts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JournalState {
    Planned,
    Copied,
    Verified,
    Committed,
    Failed,
    RolledBack,
    Resolved,
    Ignored,
}

impl JournalState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Planned => "planned",
            Self::Copied => "copied",
            Self::Verified => "verified",
            Self::Committed => "committed",
            Self::Failed => "failed",
            Self::RolledBack => "rolled_back",
            Self::Resolved => "resolved",
            Self::Ignored => "ignored",
        }
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "planned" => Some(Self::Planned),
            "copied" => Some(Self::Copied),
            "verified" => Some(Self::Verified),
            "committed" => Some(Self::Committed),
            "failed" => Some(Self::Failed),
            "rolled_back" => Some(Self::RolledBack),
            "resolved" => Some(Self::Resolved),
            "ignored" => Some(Self::Ignored),
            _ => None,
        }
    }

    /// Returns true for terminal states excluded by `JournalFilter::incomplete_only`.
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Committed | Self::Failed | Self::RolledBack | Self::Resolved | Self::Ignored
        )
    }
}

impl fmt::Display for JournalState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalEntryInput {
    pub op_group_id: String,
    pub op_type: JournalOpType,
    pub state: JournalState,
    pub host_id: Option<String>,
    pub asset_id: Option<i64>,
    pub file_id: Option<i64>,
    pub src_storage_id: Option<String>,
    pub src_rel_path: Option<String>,
    pub dst_storage_id: Option<String>,
    pub dst_rel_path: Option<String>,
    pub expected_algo: Option<String>,
    pub expected_hash: Option<String>,
    pub actual_hash: Option<String>,
    pub byte_size: Option<i64>,
    pub error_message: Option<String>,
}

impl JournalEntryInput {
    /// Start building a journal entry with required group, operation type, and initial state.
    pub fn new(
        op_group_id: impl Into<String>,
        op_type: JournalOpType,
        state: JournalState,
    ) -> Self {
        Self {
            op_group_id: op_group_id.into(),
            op_type,
            state,
            host_id: None,
            asset_id: None,
            file_id: None,
            src_storage_id: None,
            src_rel_path: None,
            dst_storage_id: None,
            dst_rel_path: None,
            expected_algo: None,
            expected_hash: None,
            actual_hash: None,
            byte_size: None,
            error_message: None,
        }
    }

    pub fn with_host(mut self, host_id: impl Into<String>) -> Self {
        self.host_id = Some(host_id.into());
        self
    }

    pub fn with_asset_id(mut self, asset_id: Option<i64>) -> Self {
        self.asset_id = asset_id;
        self
    }

    pub fn with_file_id(mut self, file_id: Option<i64>) -> Self {
        self.file_id = file_id;
        self
    }

    pub fn with_src(mut self, storage_id: Option<String>, rel_path: Option<String>) -> Self {
        self.src_storage_id = storage_id;
        self.src_rel_path = rel_path;
        self
    }

    pub fn with_dst(mut self, storage_id: Option<String>, rel_path: Option<String>) -> Self {
        self.dst_storage_id = storage_id;
        self.dst_rel_path = rel_path;
        self
    }

    pub fn with_expected_hash(mut self, algo: impl Into<String>, hash: Option<String>) -> Self {
        self.expected_algo = Some(algo.into());
        self.expected_hash = hash;
        self
    }

    pub fn with_actual_hash(mut self, hash: Option<String>) -> Self {
        self.actual_hash = hash;
        self
    }

    pub fn with_byte_size(mut self, byte_size: u64) -> Self {
        self.byte_size = Some(byte_size as i64);
        self
    }

    pub fn with_error(mut self, error_message: Option<String>) -> Self {
        self.error_message = error_message;
        self
    }

    pub fn finish_committed(mut self, actual_hash: Option<String>) -> Self {
        self.state = JournalState::Committed;
        self.actual_hash = actual_hash;
        self.error_message = None;
        self
    }

    pub fn finish_failed(
        mut self,
        actual_hash: Option<String>,
        error_message: Option<String>,
    ) -> Self {
        self.state = JournalState::Failed;
        self.actual_hash = actual_hash;
        self.error_message = error_message;
        self
    }
}

/// Row read from `operation_journal`.
///
/// Read-side unknown-value policy: `op_type` and `state` are preserved as raw `String`s so
/// legacy or future values in existing SQLite catalogs never fail deserialization and the JSON
/// contract remains unchanged. Callers that need typed matching can use `op_type_enum()` /
/// `state_enum()`.
#[derive(Debug, Clone, Serialize)]
pub struct JournalRow {
    pub id: i64,
    pub op_group_id: String,
    pub op_type: String,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub src_storage_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub src_rel_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dst_storage_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dst_rel_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_algo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub byte_size: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl JournalRow {
    /// Parse `op_type` into a known [`JournalOpType`], returning `None` for unknown values.
    pub fn op_type_enum(&self) -> Option<JournalOpType> {
        JournalOpType::parse_str(&self.op_type)
    }

    /// Parse `state` into a known [`JournalState`], returning `None` for unknown values.
    pub fn state_enum(&self) -> Option<JournalState> {
        JournalState::parse_str(&self.state)
    }
}

#[derive(Debug, Clone, Default)]
pub struct JournalFilter {
    pub op_type: Option<String>,
    pub state: Option<String>,
    pub incomplete_only: bool,
    pub limit: Option<usize>,
}
