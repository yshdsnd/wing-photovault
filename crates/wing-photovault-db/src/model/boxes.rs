use super::*;

#[derive(Debug, Clone)]
pub struct QuarantineRecordInput {
    pub file_id: i64,
    pub asset_id: Option<i64>,
    pub content_id: i64,
    pub orig_storage_id: String,
    pub orig_rel_path: String,
    pub orig_role: String,
    pub quarantine_path: String,
    pub hash_algo: String,
    pub hash_hex: String,
    pub byte_size: i64,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct QuarantineRecordRow {
    pub id: i64,
    pub file_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_id: Option<i64>,
    pub content_id: i64,
    pub orig_storage_id: String,
    pub orig_rel_path: String,
    pub orig_role: String,
    pub quarantine_path: String,
    pub hash_algo: String,
    pub hash_hex: String,
    pub byte_size: i64,
    pub reason: String,
    pub status: String,
    pub quarantined_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restored_at: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TrashRecordInput {
    pub file_id: i64,
    pub asset_id: Option<i64>,
    pub content_id: i64,
    pub orig_storage_id: String,
    pub orig_rel_path: String,
    pub orig_role: String,
    pub trash_path: String,
    pub hash_algo: String,
    pub hash_hex: String,
    pub byte_size: i64,
    pub reason: String,
    pub is_last_copy: bool,
    pub expires_at: Option<String>,
}

/// Metadata for restoring a quarantined/trashed file to a different path or filename
/// inside a managed Vault storage.
#[derive(Debug, Clone)]
pub struct VaultRestoreDest {
    pub storage_id: String,
    pub rel_path: String,
    pub file_name: String,
    pub file_stem: String,
    pub ext: String,
    pub byte_size: i64,
    pub mtime_ns: i64,
}

/// How a quarantine/trash restore should update the catalog `files` table.
#[derive(Debug, Clone)]
pub enum RestoreCommitMode {
    /// Restored back to the original `(orig_storage_id, orig_rel_path)`.
    Original,
    /// Restored to a different path/filename inside a managed Vault storage.
    VaultPath(VaultRestoreDest),
    /// Exported/restored outside any managed Vault storage (do not mark `files` present).
    External,
}

#[derive(Debug, Clone, Serialize)]
pub struct TrashRecordRow {
    pub id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_id: Option<i64>,
    pub orig_storage_id: String,
    pub orig_rel_path: String,
    pub orig_role: String,
    pub trash_path: String,
    pub hash_algo: String,
    pub hash_hex: String,
    pub byte_size: i64,
    pub reason: String,
    pub is_last_copy: bool,
    pub status: String,
    pub trashed_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restored_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct TrashSummary {
    pub trashed_count: u64,
    pub trashed_bytes: u64,
    pub expired_count: u64,
    pub expired_bytes: u64,
    pub last_copy_count: u64,
}
