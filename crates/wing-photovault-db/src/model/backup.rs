use super::*;

#[derive(Debug, Clone)]
pub struct SyncBackupCandidateRow {
    pub file_id: i64,
    pub asset_id: Option<i64>,
    pub content_id: i64,
    pub src_storage_id: String,
    pub src_tier: String,
    pub rel_path: String,
    pub file_name: String,
    pub file_stem: String,
    pub ext: String,
    pub byte_size: u64,
    pub mtime_ns: i64,
    pub ctime_ns: Option<i64>,
    pub media_kind: MediaKind,
    pub format: String,
    pub role: String,
    pub hash_algo: HashAlgorithm,
    pub hash_hex: String,
    pub partial_hash: Option<String>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct StorageVerifyStaleness {
    pub unattempted_count: u64,
    pub oldest_attempt_at_ns: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct VerifyCandidateRow {
    pub file_id: i64,
    pub asset_id: Option<i64>,
    pub content_id: i64,
    pub storage_id: String,
    pub rel_path: String,
    pub byte_size: u64,
    pub mtime_ns: i64,
    pub hash_algo: HashAlgorithm,
    pub expected_hash: String,
    pub last_verified_at: Option<String>,
    pub last_attempted_at: Option<String>,
}

#[derive(Debug, Clone)]
pub struct BackupCopyLocation {
    pub file_id: i64,
    pub storage_id: String,
    pub rel_path: String,
    pub byte_size: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConflictFileDetail {
    pub file_id: i64,
    pub asset_id: Option<i64>,
    pub content_id: Option<i64>,
    pub storage_id: String,
    pub rel_path: String,
    pub role: String,
    pub presence: String,
    pub byte_size: i64,
    pub mtime_ns: i64,
    pub hash_algo: Option<String>,
    pub hash_hex: Option<String>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub captured_at: Option<String>,
    pub camera_model: Option<String>,
}
