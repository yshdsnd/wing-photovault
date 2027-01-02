use super::*;

#[derive(Debug, Clone)]
pub struct ExistingFileSig {
    pub file_id: i64,
    pub byte_size: u64,
    pub mtime_ns: i64,
    pub content_id: Option<i64>,
    pub asset_id: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct UpsertFileInput {
    pub storage_id: String,
    pub rel_path: String,
    pub file_name: String,
    pub file_stem: String,
    pub ext: String,
    pub byte_size: u64,
    pub mtime_ns: i64,
    pub ctime_ns: Option<i64>,
    pub media_kind: MediaKind,
    pub format: String,
    pub role: FileRole,
    pub hash_algo: HashAlgorithm,
    pub hash_hex: String,
    pub partial_hash: Option<String>,
    pub metadata: Option<ExtractedMetadata>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct PairReport {
    pub pairs_merged: u64,
    pub ambiguous_skipped: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SidecarConflict {
    pub file_id: i64,
    pub storage_id: String,
    pub rel_path: String,
    pub candidate_asset_id: i64,
    pub existing_asset_ids: Vec<i64>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SidecarLinkReport {
    pub linked: u64,
    pub unmatched_or_ambiguous: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<SidecarConflict>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Relocation {
    pub old_path: String,
    pub new_path: String,
    pub reconciled: bool,
    pub evidence: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileOutcome {
    Completed {
        files_missing: u64,
        relocations: Vec<Relocation>,
    },
    Interrupted,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ScanRunSummary {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub relocations: Vec<Relocation>,
    pub scan_run_id: i64,
    pub storage_id: String,
    pub mode: String,
    pub status: String,
    pub files_scanned: u64,
    pub files_added: u64,
    pub files_updated: u64,
    pub files_skipped: u64,
    pub files_missing: u64,
    pub bytes_hashed: u64,
    pub error_count: u64,
    pub raw_jpeg_merged: u64,
}
