use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;

use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use wing_photovault_core::config::StorageConfig;
use wing_photovault_core::metadata::{
    is_full_frame_crop, resolve_focal_length_35mm, resolve_lens_alias, split_lens_extender,
    Focal35Source,
};
use wing_photovault_core::model::{
    classify_extension, sidecar_parent_stem, ExtractedMetadata, FileRole, HashAlgorithm,
    MediaKind, Presence, ScanManifestRecord, StorageStatus,
};

use crate::error::{DbError, DbResult};
use crate::migrations::run_migrations;

mod standard;
#[cfg(test)]
mod workloads;

pub struct Database {
    conn: Connection,
}

#[derive(Debug, Clone)]
pub struct ExistingFileSig {
    pub file_id: i64,
    pub byte_size: u64,
    pub mtime_ns: i64,
    pub content_id: Option<i64>,
    pub asset_id: Option<i64>,
}

/// Compact, immutable snapshot for the incremental scan walker. Keep paths
/// together and compare the full UTF-8 bytes, not just a path hash.
#[derive(Default)]
pub struct ScanIndex {
    paths: String,
    entries: Vec<ScanEntry>,
    registered: usize,
}

struct ScanEntry {
    path: std::ops::Range<usize>,
    file_id: i64,
    byte_size: u64,
    mtime_ns: i64,
}

impl ScanIndex {
    pub fn registered_count(&self) -> usize {
        self.registered
    }

    pub fn unchanged_id(&self, path: &str, byte_size: u64, mtime_ns: i64) -> Option<i64> {
        let i = self.entries.binary_search_by(|entry| {
            self.paths[entry.path.clone()].cmp(path)
        }).ok()?;
        let entry = &self.entries[i];
        (entry.byte_size == byte_size && entry.mtime_ns == mtime_ns).then_some(entry.file_id)
    }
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnlinkAffectedFile {
    pub file_id: i64,
    pub storage_id: String,
    pub rel_path: String,
    pub role: String,
    pub presence: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct UnlinkDerivativePlan {
    pub file_id: i64,
    pub storage_id: String,
    pub rel_path: String,
    pub old_asset_id: i64,
    pub content_id: Option<i64>,
    pub affected_files: Vec<UnlinkAffectedFile>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UnlinkDerivativeResult {
    pub file_id: i64,
    pub storage_id: String,
    pub rel_path: String,
    pub old_asset_id: i64,
    pub new_asset_id: i64,
    pub affected_files: Vec<UnlinkAffectedFile>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DerivativeConfidence {
    Low,
    Medium,
    High,
}

impl DerivativeConfidence {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Medium => "medium",
            Self::Low => "low",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::High => "HIGH",
            Self::Medium => "MED ",
            Self::Low => "LOW ",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "high" | "h" => Some(Self::High),
            "medium" | "med" | "m" => Some(Self::Medium),
            "low" | "l" => Some(Self::Low),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DerivativeLinkOptions {
    /// Preview matches without modifying the database.
    pub dry_run: bool,
    /// Optional filter restricting candidate derivative JPEGs to a single storage ID
    /// (original RAW/JPEG targets are still searched across all storages).
    pub storage_id: Option<String>,
    /// Optional boundary-aware relative path exact/folder-prefix filter against candidate derivative `rel_path`
    /// (e.g. `2017/` matches `2017/a.jpg` but not `old/2017/b.jpg`).
    pub path_prefix: Option<String>,
    /// Optional case-insensitive substring or glob (`*`, `?`) filter against candidate derivative `rel_path`
    /// (original RAW/JPEG targets are still searched across all paths).
    pub path_contains: Option<String>,
    /// Optional case-insensitive regex filter against candidate derivative `rel_path`.
    pub path_regex: Option<String>,
    /// Also link retouched/resized JPEG derivatives to original JPEG-only assets (when no RAW exists).
    pub include_jpeg_to_jpeg: bool,
    /// Also link transcoded/exported video derivatives (e.g. `.mp4`) to original video assets (e.g. `.MOV`/`.AVI`).
    pub include_video_to_video: bool,
    /// Minimum confidence level required to link/include a match (`Low` = all).
    pub min_confidence: DerivativeConfidence,
    /// Optional exact confidence filter (e.g., inspect or apply only `low` or `medium` matches).
    pub exact_confidence: Option<DerivativeConfidence>,
    /// Optional case-insensitive substring filter against the formatted evidence string
    /// (e.g. `j2j:`, `ts+model+stem+exposure`, `no-serial`).
    pub evidence_contains: Option<String>,
    /// Optional inclusive capture-date lower bound (`YYYY`, `YYYY-MM`, `YYYY-MM-DD`, or ISO timestamp).
    pub captured_from: Option<String>,
    /// Optional inclusive capture-date upper bound (`YYYY`, `YYYY-MM`, `YYYY-MM-DD`, or ISO timestamp).
    pub captured_to: Option<String>,
}

impl Default for DerivativeLinkOptions {
    fn default() -> Self {
        Self {
            dry_run: false,
            storage_id: None,
            path_prefix: None,
            path_contains: None,
            path_regex: None,
            include_jpeg_to_jpeg: true,
            include_video_to_video: true,
            min_confidence: DerivativeConfidence::Low,
            exact_confidence: None,
            evidence_contains: None,
            captured_from: None,
            captured_to: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DerivativeMatchRow {
    pub derivative_asset_id: i64,
    pub target_asset_id: i64,
    pub derivative_file_ids: Vec<i64>,
    pub derivative_path: String,
    pub target_path: String,
    pub captured_at: String,
    pub match_reason: String,
    pub confidence: DerivativeConfidence,
    pub evidence: String,
    pub matched_signals: Vec<String>,
    pub missing_signals: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DerivativeAmbiguousRow {
    pub derivative_asset_id: i64,
    pub derivative_path: String,
    pub captured_at: String,
    pub candidate_paths: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct DerivativeLinkReport {
    pub dry_run: bool,
    pub scanned_jpeg_assets: u64,
    #[serde(default)]
    pub scanned_video_assets: u64,
    pub linked_assets: u64,
    pub linked_files: u64,
    pub by_confidence: BTreeMap<String, u64>,
    pub by_evidence: BTreeMap<String, u64>,
    pub by_reason: BTreeMap<String, u64>,
    pub filtered_by_confidence: u64,
    pub filtered_by_evidence: u64,
    pub ambiguous_skipped: u64,
    pub matches: Vec<DerivativeMatchRow>,
    pub ambiguous_samples: Vec<DerivativeAmbiguousRow>,
}

#[derive(Debug, Clone)]
pub struct JournalEntryInput {
    pub op_group_id: String,
    pub op_type: String,
    pub state: String,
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

#[derive(Debug, Clone, Default)]
pub struct JournalFilter {
    pub op_type: Option<String>,
    pub state: Option<String>,
    pub incomplete_only: bool,
    pub limit: Option<usize>,
}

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
}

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

#[derive(Debug, Clone)]
pub struct BackupCopyLocation {
    pub file_id: i64,
    pub storage_id: String,
    pub rel_path: String,
    pub byte_size: i64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ScanRunSummary {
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageStatsRow {
    pub storage_id: String,
    pub root_path: String,
    pub media_type: String,
    pub tier: String,
    pub priority: i32,
    pub access_mode: String,
    pub backup_mode: String,
    pub status: String,
    pub failure_domain: Option<String>,
    pub present_files: i64,
    pub missing_files: i64,
    pub total_bytes: i64,
    pub last_seen_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusReport {
    pub schema_version: i64,
    pub total_assets: i64,
    pub total_contents: i64,
    pub total_present_files: i64,
    pub total_missing_files: i64,
    pub total_present_bytes: i64,
    pub storages: Vec<StorageStatsRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BucketCount {
    pub label: String,
    pub count: i64,
    pub total_bytes: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatsReport {
    pub total_assets: i64,
    pub total_contents: i64,
    pub total_present_files: i64,
    pub total_present_bytes: i64,
    pub backed_up_contents: i64,
    pub backed_up_2plus_domains: i64,
    pub by_backup_domain: Vec<BucketCount>,
    pub by_format: Vec<BucketCount>,
    pub by_camera: Vec<BucketCount>,
    pub by_lens: Vec<BucketCount>,
    pub by_storage: Vec<StorageStatsRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageCoverageStorage {
    pub storage_id: String,
    pub tier: String,
    pub media_type: String,
    pub priority: i32,
    pub is_backup: bool,
    pub failure_domain: String,
    pub present_contents: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageCoverageSegment {
    pub storage_ids: Vec<String>,
    pub content_count: u64,
    pub total_bytes: u64,
    pub has_backup: bool,
    pub backup_domains: u64,
    pub local_copy_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageCoverageReport {
    pub total_contents: u64,
    pub total_bytes: u64,
    pub backed_up_contents: u64,
    pub backed_up_bytes: u64,
    pub backed_up_2plus_contents: u64,
    pub unbacked_contents: u64,
    pub unbacked_bytes: u64,
    pub local_overlap_contents: u64,
    pub local_overlap_bytes: u64,
    pub storages: Vec<StorageCoverageStorage>,
    pub segments: Vec<StorageCoverageSegment>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YearStatsRow {
    pub year: String,
    pub assets: i64,
    pub active_days: i64,
    pub top_camera: Option<String>,
    pub top_lens: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GearTimelineRow {
    pub name: String,
    pub assets: i64,
    pub active_days: i64,
    pub first_captured: Option<String>,
    pub last_captured: Option<String>,
    pub top_partner: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GearHistoryReport {
    pub cameras: Vec<GearTimelineRow>,
    pub lenses: Vec<GearTimelineRow>,
}

#[derive(Debug, Clone, Default)]
pub struct StatsFilter {
    /// Filter assets to a specific 4-digit capture year (e.g. `"2025"`).
    pub year: Option<String>,
    /// Case-insensitive substring filter on `assets.camera_model`.
    pub camera: Option<String>,
    /// Case-insensitive substring filter on `assets.lens_model`.
    pub lens: Option<String>,
    /// Split lens + teleconverter strings so both parent lens and extender are credited.
    pub split_extenders: bool,
}

impl StatsFilter {
    pub fn has_asset_filter(&self) -> bool {
        self.year.is_some() || self.camera.is_some() || self.lens.is_some()
    }

    pub fn is_default(&self) -> bool {
        !self.has_asset_filter() && !self.split_extenders
    }

    /// Build a deterministic cache key for `summary_cache`.
    pub fn cache_key(&self, prefix: &str, extra: &str) -> String {
        if self.is_default() && extra.is_empty() {
            return format!("{prefix}:default");
        }
        let y = self.year.as_deref().unwrap_or("");
        let c = self.camera.as_deref().unwrap_or("");
        let l = self.lens.as_deref().unwrap_or("");
        let se = if self.split_extenders { 1 } else { 0 };
        format!("{prefix}:y={y}|c={c}|l={l}|se={se}|x={extra}")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FocalBucketRow {
    pub label: String,
    pub count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FocalExactRow {
    pub focal_mm: i64,
    pub count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CameraCropSummary {
    pub camera: String,
    pub crop_factor: f64,
    pub source: String,
    pub count: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Focal35DistributionReport {
    pub resolved_count: i64,
    pub converted_non_ff_count: i64,
    pub exif_35mm_count: i64,
    pub crop_calculated_count: i64,
    pub unresolved_count: i64,
    pub unresolved_cameras: Vec<String>,
    pub applied_crop_factors: Vec<CameraCropSummary>,
    pub min_mm: Option<f64>,
    pub max_mm: Option<f64>,
    pub avg_mm: Option<f64>,
    pub buckets: Vec<FocalBucketRow>,
    pub top_exact_mm: Vec<FocalExactRow>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FocalDistributionReport {
    pub total_with_focal: i64,
    pub min_mm: Option<f64>,
    pub max_mm: Option<f64>,
    pub avg_mm: Option<f64>,
    pub buckets: Vec<FocalBucketRow>,
    pub top_exact_mm: Vec<FocalExactRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub equiv_35mm: Option<Focal35DistributionReport>,
}

#[derive(Debug, Clone, Default)]
pub struct DuplicateFilter {
    /// Restrict detection to duplicates within a single storage ID.
    pub storage_id: Option<String>,
    /// Optional boundary-aware relative path prefix filter (e.g. `2017/` matches `2017/a.jpg` but not `20170/a.jpg`).
    pub path_prefix: Option<String>,
    /// Optional case-insensitive substring or glob (`*`, `?`) filter against relative path.
    pub path_contains: Option<String>,
    /// Optional case-insensitive regex filter against relative path.
    pub path_regex: Option<String>,
    /// Also include within-storage duplicates found inside `read_only`/`backup`/`external` storages.
    /// Cross-tier intentional backups (e.g. 1 Hot + 1 Backup) are NEVER reported as duplicates.
    pub include_backups: bool,
    /// Include sidecar files (`.xmp`, `.thm`); defaults to `false`.
    pub include_sidecars: bool,
    /// Only report groups whose single-file size is >= `min_bytes`.
    pub min_bytes: u64,
    /// Maximum number of groups to return (`None` or `Some(0)` = unlimited).
    pub limit: Option<usize>,
}

/// Compile a user-supplied `--path-regex` pattern with case-insensitive matching by default
/// (override with `(?-i)`) and a bounded NFA/DFA size limit to protect against hostile patterns.
pub fn compile_path_regex(pattern: &str) -> DbResult<regex::Regex> {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return Err(DbError::InvalidInput(
            "--path-regex pattern must not be empty".to_string(),
        ));
    }
    regex::RegexBuilder::new(trimmed)
        .case_insensitive(true)
        .size_limit(1 << 20)
        .build()
        .map_err(|e| DbError::InvalidInput(format!("invalid --path-regex '{pattern}': {e}")))
}

/// Iterative O(N*M) glob matcher supporting `*` (0+ chars) and `?` (any 1 char).
fn glob_match_chars(pat: &[char], text: &[char]) -> bool {
    let (mut p, mut t) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;
    while t < text.len() {
        if p < pat.len() && (pat[p] == '?' || pat[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pat.len() && pat[p] == '*' {
            star_idx = Some(p);
            match_idx = t;
            p += 1;
        } else if let Some(si) = star_idx {
            p = si + 1;
            match_idx += 1;
            t = match_idx;
        } else {
            return false;
        }
    }
    while p < pat.len() && pat[p] == '*' {
        p += 1;
    }
    p == pat.len()
}

/// Boundary-aware case-insensitive path prefix + substring/glob (`*`, `?`) matcher
/// for relative catalog paths.
pub fn matches_rel_path_filter(
    rel_path: &str,
    path_prefix: Option<&str>,
    path_contains: Option<&str>,
) -> bool {
    matches_rel_path_filter_with_regex(rel_path, path_prefix, path_contains, None)
}

/// Boundary-aware case-insensitive path prefix + substring/glob (`*`, `?`) + optional regex matcher
/// for relative catalog paths.
pub fn matches_rel_path_filter_with_regex(
    rel_path: &str,
    path_prefix: Option<&str>,
    path_contains: Option<&str>,
    path_regex: Option<&regex::Regex>,
) -> bool {
    let raw_norm = rel_path.replace('\\', "/");
    let norm_path = raw_norm.to_ascii_lowercase();
    if let Some(pfx) = path_prefix {
        let clean = pfx
            .replace('\\', "/")
            .trim_matches('/')
            .to_ascii_lowercase();
        if !clean.is_empty()
            && norm_path != clean
            && !norm_path.starts_with(&format!("{clean}/"))
        {
            return false;
        }
    }
    if let Some(sub) = path_contains {
        let norm_sub = sub.trim().replace('\\', "/").to_ascii_lowercase();
        let anchored = norm_sub.starts_with('/');
        let clean = norm_sub.trim_start_matches('/');
        if !clean.is_empty() {
            let ok = if clean.contains('*') || clean.contains('?') {
                let mut glob = String::with_capacity(clean.len() + 2);
                if !anchored && !clean.starts_with('*') {
                    glob.push('*');
                }
                glob.push_str(clean);
                if clean.ends_with('/') {
                    glob.push('*');
                }
                let pat_chars: Vec<char> = glob.chars().collect();
                let text_chars: Vec<char> = norm_path.chars().collect();
                glob_match_chars(&pat_chars, &text_chars)
            } else if anchored {
                norm_path.starts_with(clean)
            } else {
                norm_path.contains(clean)
            };
            if !ok {
                return false;
            }
        }
    }
    if let Some(re) = path_regex {
        if !re.is_match(&raw_norm) {
            return false;
        }
    }
    true
}

#[derive(Debug, Clone, Serialize)]
pub struct DuplicateFileRow {
    pub file_id: i64,
    pub asset_id: Option<i64>,
    pub storage_id: String,
    pub rel_path: String,
    pub tier: String,
    pub access_mode: String,
    pub backup_mode: String,
    pub role: String,
    pub protected: bool,
    /// Advisory role: `"keep"`, `"duplicate"`, or `"protected"`.
    pub recommendation: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DuplicateGroup {
    pub content_id: i64,
    pub hash_algo: String,
    pub hash_hex: String,
    pub format: String,
    pub byte_size: i64,
    pub total_copies: usize,
    pub actionable_copies: usize,
    pub protected_copies: usize,
    pub reclaimable_bytes: i64,
    pub redundant_bytes: i64,
    pub files: Vec<DuplicateFileRow>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct DuplicateReport {
    pub total_groups: usize,
    pub returned_groups: usize,
    pub actionable_groups: usize,
    pub protected_only_groups: usize,
    pub total_redundant_files: usize,
    pub actionable_redundant_files: usize,
    pub total_redundant_bytes: i64,
    pub reclaimable_bytes: i64,
    pub groups: Vec<DuplicateGroup>,
}

/// Opaque-style keyset pagination cursor for `find_page`, matching
/// `ORDER BY COALESCE(a.captured_at, '') DESC, f.id ASC`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindCursor {
    pub captured_at: String,
    pub file_id: i64,
}

impl FindCursor {
    pub fn encode(&self) -> String {
        format!("v1:{}:{}", self.file_id, self.captured_at)
    }

    pub fn decode(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        let rest = trimmed
            .strip_prefix("v1:")
            .ok_or_else(|| "invalid cursor format: expected 'v1:<file_id>:<captured_at>'".to_string())?;
        let (id_str, captured_at) = rest
            .split_once(':')
            .ok_or_else(|| "invalid cursor format: missing separator".to_string())?;
        let file_id: i64 = id_str
            .parse()
            .map_err(|_| "invalid cursor file_id: expected positive integer".to_string())?;
        if file_id <= 0 {
            return Err("invalid cursor file_id: must be > 0".to_string());
        }
        if captured_at.len() > 64 || captured_at.chars().any(|c| c.is_control()) {
            return Err("invalid cursor captured_at value".to_string());
        }
        if !captured_at.is_empty() && !is_valid_cursor_timestamp(captured_at) {
            return Err(format!(
                "invalid cursor captured_at '{captured_at}': expected empty or ISO-8601 date/timestamp (e.g. `2026-12-06T13:53:22`)"
            ));
        }
        Ok(Self {
            captured_at: captured_at.to_string(),
            file_id,
        })
    }
}

fn is_valid_cursor_timestamp(s: &str) -> bool {
    chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok()
        || chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S").is_ok()
        || chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f").is_ok()
        || chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").is_ok()
        || chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f").is_ok()
        || chrono::DateTime::parse_from_rfc3339(s).is_ok()
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FindFilter {
    pub storage_id: Option<String>,
    pub format: Option<String>,
    pub camera: Option<String>,
    pub lens: Option<String>,
    pub from_date: Option<String>,
    pub to_date: Option<String>,
    pub min_focal_mm: Option<f64>,
    pub max_focal_mm: Option<f64>,
    pub min_iso: Option<i64>,
    pub max_iso: Option<i64>,
    pub min_f_number: Option<f64>,
    pub max_f_number: Option<f64>,
    /// Boundary-aware exact file or folder-prefix match (`2017/` matches `2017/a.jpg`, never `old/2017/b.jpg`).
    pub path_prefix: Option<String>,
    pub path_contains: Option<String>,
    pub path_regex: Option<String>,
    pub asset_id: Option<i64>,
    pub file_id: Option<i64>,
    pub role: Option<String>,
    /// File presence filter: `None` or `Some("present")` (default), `Some("missing")`,
    /// `Some("corrupted")`, or `Some("all")`.
    pub presence: Option<String>,
    pub unbacked_only: bool,
    /// Only include files whose content_id also exists (`presence = 'present'`) on every listed storage.
    pub on_storages: Vec<String>,
    /// Exclude files whose content_id exists (`presence = 'present'`) on any listed storage.
    pub not_on_storages: Vec<String>,
    /// Only include files whose `files.created_at >= added_since` (RFC3339 UTC).
    pub added_since: Option<String>,
    /// Only include files whose `files.updated_at >= updated_since` (RFC3339 UTC).
    pub updated_since: Option<String>,
    pub limit: Option<i64>,
    pub cursor: Option<FindCursor>,
}

#[derive(Debug, Clone, Default)]
pub struct PruneMissingFilter {
    pub storage_id: Option<String>,
    /// Boundary-aware exact file or folder-prefix match (`2017/` matches `2017/a.jpg`, never `old/2017/b.jpg`).
    pub path_prefix: Option<String>,
    pub path_contains: Option<String>,
    pub path_regex: Option<String>,
    /// Maximum number of missing rows to prune (`None` = unlimited).
    pub max_delete: Option<usize>,
    /// Maximum number of sample paths to include in the report (`None` = unlimited).
    pub sample_limit: Option<usize>,
}

fn normalize_path_prefix(raw: &str) -> String {
    raw.trim()
        .replace('\\', "/")
        .trim_start_matches('/')
        .trim_end_matches('*')
        .trim_end_matches('/')
        .to_string()
}

fn escape_like_prefix_dir(normalized_prefix: &str) -> String {
    let mut out = String::with_capacity(normalized_prefix.len() + 2);
    for ch in normalized_prefix.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            other => out.push(other),
        }
    }
    out.push('/');
    out.push('%');
    out
}

fn escape_like_contains(needle: &str) -> String {
    let norm = needle.trim().replace('\\', "/");
    let anchored = norm.starts_with('/');
    let trimmed = norm.trim_start_matches('/');
    let has_wildcard = trimmed.contains('*') || trimmed.contains('?');
    let mut out = String::with_capacity(trimmed.len() + 2);
    if !anchored && !trimmed.starts_with('*') {
        out.push('%');
    }
    for ch in trimmed.chars() {
        match ch {
            '*' => out.push('%'),
            '?' => out.push('_'),
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            other => out.push(other),
        }
    }
    if !has_wildcard || trimmed.ends_with('/') {
        out.push('%');
    }
    out
}

/// Convert a normalized root-anchored glob pattern (`*`, `?`) into a SQL `LIKE` pattern
/// with `\` as the escape character.
fn escape_like_glob_anchored(normalized_pattern: &str) -> String {
    let mut out = String::with_capacity(normalized_pattern.len() + 2);
    for ch in normalized_pattern.chars() {
        match ch {
            '*' => out.push('%'),
            '?' => out.push('_'),
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            other => out.push(other),
        }
    }
    out
}

/// Append SQL filters for:
/// - `target_path`: `<storage>:<path>` target (exact file or directory prefix when no wildcards;
///   root-anchored glob matching both file paths and directory subtrees when `*` or `?` is present).
/// - `path_contains`: `--path` / `--path-contains` case-insensitive substring or glob (`*`, `?`).
fn append_target_path_and_contains_sql(
    sql: &mut String,
    binds: &mut Vec<rusqlite::types::Value>,
    col: &str,
    target_path: Option<&str>,
    path_contains: Option<&str>,
) {
    if let Some(pfx) = target_path {
        let norm = pfx.replace('\\', "/").trim_matches('/').to_string();
        if !norm.is_empty() {
            if norm.contains('*') || norm.contains('?') {
                let exact_glob = escape_like_glob_anchored(&norm);
                let dir_glob = format!("{exact_glob}/%");
                sql.push_str(&format!(
                    " AND (LOWER({col}) LIKE LOWER(?) ESCAPE '\\' OR LOWER({col}) LIKE LOWER(?) ESCAPE '\\')"
                ));
                binds.push(exact_glob.into());
                binds.push(dir_glob.into());
            } else {
                sql.push_str(&format!(
                    " AND (LOWER({col}) = LOWER(?) OR LOWER({col}) LIKE LOWER(?) ESCAPE '\\')"
                ));
                binds.push(norm.clone().into());
                binds.push(escape_like_prefix_dir(&norm).into());
            }
        }
    }
    if let Some(sub) = path_contains {
        let trimmed = sub.trim();
        if !trimmed.is_empty() {
            sql.push_str(&format!(" AND LOWER({col}) LIKE LOWER(?) ESCAPE '\\'"));
            binds.push(escape_like_contains(trimmed).into());
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct PruneMissingReport {
    pub dry_run: bool,
    pub matched_files: u64,
    pub skipped_quarantined: u64,
    pub deleted_files: u64,
    pub deleted_orphan_assets: u64,
    pub deleted_orphan_contents: u64,
    pub sample_paths: Vec<String>,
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

#[derive(Debug, Clone, Serialize)]
pub struct DeleteCandidateRow {
    pub file_id: i64,
    pub asset_id: Option<i64>,
    pub content_id: Option<i64>,
    pub storage_id: String,
    pub rel_path: String,
    pub role: String,
    pub presence: String,
    pub byte_size: i64,
    pub hash_algo: Option<String>,
    pub hash_hex: Option<String>,
    pub total_present_copies_of_content: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct MoveCandidateRow {
    pub file_id: i64,
    pub asset_id: Option<i64>,
    pub content_id: Option<i64>,
    pub storage_id: String,
    pub rel_path: String,
    pub folder: String,
    pub role: String,
    pub byte_size: i64,
    pub hash_algo: String,
    pub hash_hex: Option<String>,
    pub is_backed_up: bool,
    pub is_hot_pinned: bool,
    pub captured_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MoveFolderSummary {
    pub folder: String,
    pub files: u64,
    pub bytes: u64,
    pub backed_up_files: u64,
    pub unbacked_files: u64,
    pub pinned_files: u64,
    pub oldest_captured_at: Option<String>,
    pub newest_captured_at: Option<String>,
}

/// Derive a logical event/date folder key from a catalog `rel_path`:
/// - `2025/2025_08_15/100EOSR5/IMG_0001.CR3` -> `2025/2025_08_15`
/// - `2025/2025_08_15/IMG_0001.CR3` -> `2025/2025_08_15`
/// - `2025_08_15/IMG_0001.CR3` -> `2025_08_15`
/// - `IMG_0001.CR3` -> `.`
pub fn extract_event_folder(rel_path: &str) -> String {
    let normalized = rel_path.replace('\\', "/");
    let parts: Vec<&str> = normalized.split('/').filter(|s| !s.is_empty()).collect();
    match parts.len() {
        0 | 1 => ".".to_string(),
        2 => parts[0].to_string(),
        _ => format!("{}/{}", parts[0], parts[1]),
    }
}

/// Group `MoveCandidateRow`s into event/date folder summaries ordered oldest-first.
pub fn summarize_move_folders(candidates: &[MoveCandidateRow]) -> Vec<MoveFolderSummary> {
    let mut map: BTreeMap<String, MoveFolderSummary> = BTreeMap::new();
    for c in candidates {
        let entry = map
            .entry(c.folder.clone())
            .or_insert_with(|| MoveFolderSummary {
                folder: c.folder.clone(),
                files: 0,
                bytes: 0,
                backed_up_files: 0,
                unbacked_files: 0,
                pinned_files: 0,
                oldest_captured_at: None,
                newest_captured_at: None,
            });
        entry.files += 1;
        entry.bytes += c.byte_size.max(0) as u64;
        if c.is_backed_up {
            entry.backed_up_files += 1;
        } else {
            entry.unbacked_files += 1;
        }
        if c.is_hot_pinned {
            entry.pinned_files += 1;
        }
        if let Some(ts) = c.captured_at.as_deref() {
            if entry
                .oldest_captured_at
                .as_deref()
                .is_none_or(|cur| ts < cur)
            {
                entry.oldest_captured_at = Some(ts.to_string());
            }
            if entry
                .newest_captured_at
                .as_deref()
                .is_none_or(|cur| ts > cur)
            {
                entry.newest_captured_at = Some(ts.to_string());
            }
        }
    }
    let mut out: Vec<MoveFolderSummary> = map.into_values().collect();
    out.sort_by(|a, b| {
        let ka = a.oldest_captured_at.as_deref().unwrap_or("9999");
        let kb = b.oldest_captured_at.as_deref().unwrap_or("9999");
        ka.cmp(kb).then_with(|| a.folder.cmp(&b.folder))
    });
    out
}

#[derive(Debug, Clone)]
pub struct CopyCandidateRow {
    pub file_id: i64,
    pub asset_id: Option<i64>,
    pub content_id: Option<i64>,
    pub storage_id: String,
    pub storage_tier: String,
    pub rel_path: String,
    pub role: String,
    pub format: String,
    pub byte_size: i64,
    pub hash_algo: String,
    pub hash_hex: Option<String>,
}

const FIND_PROBE_ASSETS: i64 = 2048;

#[derive(Clone, Copy, PartialEq, Eq)]
enum FindPlan<'a> {
    General,
    DatedPrefix,
    MatchingAssets,
    MatchingContents,
    ScanRoles,
    DateTail(&'a str),
}

#[derive(Debug, Clone, Serialize)]
pub struct FindPage {
    pub items: Vec<FindRow>,
    pub has_more: bool,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FindRow {
    pub file_id: i64,
    pub asset_id: Option<i64>,
    pub asset_public_id: Option<String>,
    pub storage_id: String,
    pub rel_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_path: Option<String>,
    pub role: String,
    pub presence: String,
    pub format: String,
    pub byte_size: i64,
    pub captured_at: Option<String>,
    pub camera_model: Option<String>,
    pub lens_model: Option<String>,
    pub focal_length_mm: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focal_length_35mm: Option<f64>,
    pub f_number: Option<f64>,
    pub shutter_speed_str: Option<String>,
    pub iso: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps: Option<f64>,
}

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

impl Database {
    pub fn open(path: &Path) -> DbResult<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let mut conn = Connection::open(path)?;
        configure_connection(&conn)?;
        register_regexp_function(&conn)?;
        run_migrations(&mut conn)?;
        Ok(Self { conn })
    }

    /// Open an existing database strictly in read-only mode (guarantees zero writes for `--dry-run`).
    pub fn open_read_only(path: &Path) -> DbResult<Self> {
        let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
            | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags)?;
        conn.execute_batch(
            "PRAGMA query_only = ON;
             PRAGMA busy_timeout = 5000;",
        )?;
        register_regexp_function(&conn)?;
        Ok(Self { conn })
    }

    pub fn open_in_memory() -> DbResult<Self> {
        let mut conn = Connection::open_in_memory()?;
        configure_connection(&conn)?;
        register_regexp_function(&conn)?;
        run_migrations(&mut conn)?;
        Ok(Self { conn })
    }

    /// Run SQLite `PRAGMA integrity_check` and return any reported error rows (empty = healthy).
    pub fn integrity_check(&self) -> DbResult<Vec<String>> {
        let mut stmt = self.conn.prepare("PRAGMA integrity_check")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut issues = Vec::new();
        for row in rows {
            let msg = row?;
            if !msg.eq_ignore_ascii_case("ok") {
                issues.push(msg);
            }
        }
        Ok(issues)
    }

    /// Create a self-contained, WAL-consistent SQLite snapshot at `dst_path` using `VACUUM INTO`,
    /// verify it with `PRAGMA integrity_check`, and atomically rename into place.
    pub fn backup_to_snapshot(&self, dst_path: &Path) -> DbResult<u64> {
        if let Some(parent) = dst_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }

        let file_name = dst_path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| DbError::InvalidInput("backup destination must include a file name".into()))?;
        let tmp_name = format!(
            ".{file_name}.wingpv-snap-{}-{}.tmp",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        );
        let tmp_path = dst_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .join(tmp_name);

        if tmp_path.exists() {
            let _ = fs::remove_file(&tmp_path);
        }

        let tmp_str = tmp_path
            .to_str()
            .ok_or_else(|| DbError::InvalidInput("non-UTF-8 snapshot path is not supported".into()))?;

        if let Err(err) = self.conn.execute("VACUUM INTO ?1", params![tmp_str]) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err.into());
        }

        // Verify the snapshot before publishing it to dst_path (Fail Closed).
        let verify_res = (|| -> DbResult<()> {
            let snap_db = Database::open_read_only(&tmp_path)?;
            let issues = snap_db.integrity_check()?;
            if !issues.is_empty() {
                return Err(DbError::InvalidInput(format!(
                    "snapshot integrity_check failed: {}",
                    issues.join("; ")
                )));
            }
            Ok(())
        })();
        if let Err(err) = verify_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        let byte_size = fs::metadata(&tmp_path)?.len();
        if dst_path.exists() {
            fs::remove_file(dst_path)?;
        }
        fs::rename(&tmp_path, dst_path)?;
        Ok(byte_size)
    }

    /// Return the current monotonic `catalog_generation` counter (0 if pre-v7 schema).
    pub fn catalog_generation(&self) -> DbResult<i64> {
        let res = self.conn.query_row(
            "SELECT CAST(value AS INTEGER) FROM catalog_meta WHERE key = 'catalog_generation'",
            [],
            |r| r.get::<_, i64>(0),
        );
        match res {
            Ok(g) => Ok(g),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(0),
            Err(rusqlite::Error::SqliteFailure(_, Some(ref msg)))
                if msg.contains("no such table") =>
            {
                Ok(0)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Increment `catalog_generation` so any cached summaries from earlier generations become stale.
    pub fn bump_catalog_generation(&self) -> DbResult<i64> {
        bump_catalog_generation_conn(&self.conn)
    }

    /// Read a cached summary JSON payload for `cache_key` if it matches the current `catalog_generation`.
    /// Works on read-only connections and gracefully returns `Ok(None)` on pre-v7 DBs or schema drift.
    pub fn read_summary_cache<T: DeserializeOwned>(&self, cache_key: &str) -> DbResult<Option<T>> {
        let has_storage_rows = cache_key == "status" || cache_key.starts_with("stats:");
        // Read timestamps and the cached generation from the same SQLite snapshot.
        let _snapshot = (has_storage_rows && self.conn.is_autocommit())
            .then(|| self.conn.unchecked_transaction())
            .transpose()?;
        let res = self.conn.query_row(
            "SELECT payload_json FROM summary_cache
             WHERE cache_key = ?1 AND generation > 0 AND generation = (
                 SELECT CAST(value AS INTEGER) FROM catalog_meta WHERE key = 'catalog_generation'
             )",
            params![cache_key],
            |r| r.get::<_, String>(0),
        );
        match res {
            Ok(json) if has_storage_rows => {
                // Heartbeats do not invalidate aggregates. Overlay the small storage
                // table at read time, including for filtered stats and late cache writes.
                let Ok(mut report) = serde_json::from_str::<serde_json::Value>(&json) else {
                    return Ok(None);
                };
                let field = if cache_key == "status" { "storages" } else { "by_storage" };
                if let Some(rows) = report.get_mut(field).and_then(|v| v.as_array_mut()) {
                    let mut stmt = self.conn.prepare("SELECT id, last_seen_at FROM storages")?;
                    let seen = stmt
                        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))?
                        .collect::<rusqlite::Result<HashMap<_, _>>>()?;
                    for row in rows {
                        let Some(ts) = row["storage_id"].as_str().and_then(|id| seen.get(id)) else {
                            return Ok(None);
                        };
                        row["last_seen_at"] = serde_json::Value::from(ts.clone());
                    }
                }
                Ok(serde_json::from_value(report).ok())
            }
            Ok(json) => Ok(serde_json::from_str::<T>(&json).ok()),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(rusqlite::Error::SqliteFailure(_, Some(ref msg)))
                if msg.contains("no such table") =>
            {
                Ok(None)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Persist a summary JSON payload into `summary_cache` tagged with the current `catalog_generation`.
    pub fn write_summary_cache<T: Serialize>(&self, cache_key: &str, value: &T) -> DbResult<()> {
        let gen = self.catalog_generation()?;
        if gen <= 0 {
            return Ok(());
        }
        let json = serde_json::to_string(value)
            .map_err(|e| DbError::InvalidInput(format!("failed to serialize summary cache: {e}")))?;
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "INSERT INTO summary_cache (cache_key, generation, payload_json, computed_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(cache_key) DO UPDATE SET
               generation = excluded.generation,
               payload_json = excluded.payload_json,
               computed_at = excluded.computed_at",
            params![cache_key, gen, json, now],
        )?;
        Ok(())
    }

    /// Best-effort write-back of an on-demand computed summary for read-only CLI commands.
    /// Silently no-ops if the DB is read-only, locked, or its generation has already advanced.
    pub fn try_cache_summary_at_path<T: Serialize>(
        db_path: &Path,
        cache_key: &str,
        expected_generation: i64,
        value: &T,
    ) {
        if expected_generation <= 0 {
            return;
        }
        if let Ok(rw_db) = Database::open(db_path) {
            let _ = rw_db.publish_if_current(expected_generation, || {
                rw_db.write_summary_cache(cache_key, value)
            });
        }
    }

    // Keep expensive reads outside the transaction. A concurrent writer after the
    // generation check makes the snapshot unwritable instead of publishing stale data.
    fn publish_if_current(&self, expected: i64, publish: impl FnOnce() -> DbResult<()>) -> DbResult<()> {
        let tx = self.conn.unchecked_transaction()?;
        if self.catalog_generation()? == expected {
            publish()?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Rebuild missing or invalid standard summaries after mutations. Reuse
    /// current entries and publish the replacements together if still current.
    pub fn refresh_standard_summaries(&self) -> DbResult<()> {
        let gen = self.catalog_generation()?;
        if gen <= 0 {
            return Ok(());
        }
        let status = self.read_summary_cache::<StatusReport>("status")?;
        let coverage = self.read_summary_cache::<StorageCoverageReport>("coverage")?;
        let stats = self.read_summary_cache::<StatsReport>("stats:default")?;
        if status.is_some() && coverage.is_some() && stats.is_some() {
            return Ok(());
        }
        if status.is_none() && coverage.is_none() && stats.is_none() {
            if let Some((status, coverage, stats)) = self.combined_summaries()? {
                return self.publish_standard(gen, Some(&status), Some(&coverage), Some(&stats));
            }
        }
        let write_status = status.is_none();
        let status = match status {
            Some(report) => report,
            None => self.status_uncached()?,
        };
        let new_coverage = coverage
            .is_none()
            .then(|| self.storage_coverage_matrix_uncached())
            .transpose()?;
        let new_stats = stats
            .is_none()
            .then(|| self.stats_with_status(&StatsFilter::default(), status.clone()))
            .transpose()?;

        self.publish_standard(
            gen,
            write_status.then_some(&status),
            new_coverage.as_ref(),
            new_stats.as_ref(),
        )
    }

    fn publish_standard(
        &self,
        gen: i64,
        status: Option<&StatusReport>,
        coverage: Option<&StorageCoverageReport>,
        stats: Option<&StatsReport>,
    ) -> DbResult<()> {
        self.publish_if_current(gen, || {
            if let Some(report) = status {
                self.write_summary_cache("status", report)?;
            }
            if let Some(report) = coverage {
                self.write_summary_cache("coverage", report)?;
            }
            if let Some(report) = stats {
                self.write_summary_cache("stats:default", report)?;
            }
            self.conn.execute(
                "DELETE FROM summary_cache WHERE generation < ?1",
                params![gen],
            )?;
            Ok(())
        })
    }

    pub fn upsert_host(&self, host_id: &str, name: &str, os: &str) -> DbResult<()> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "INSERT INTO hosts (id, name, os, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4)
             ON CONFLICT(id) DO UPDATE SET
               name = excluded.name,
               os = excluded.os,
               updated_at = excluded.updated_at",
            params![host_id, name, os, now],
        )?;
        Ok(())
    }

    pub fn upsert_storage(
        &self,
        storage: &StorageConfig,
        host_id: &str,
        status: StorageStatus,
    ) -> DbResult<()> {
        let now = Utc::now().to_rfc3339();
        let last_seen = if status == StorageStatus::Online {
            Some(now.as_str())
        } else {
            None
        };
        let root_str = storage.root.to_string_lossy();
        let priority = storage.effective_priority();
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn, rusqlite::TransactionBehavior::Immediate,
        )?;
        // Coverage depends on storage identity, ordering, kind and domains,
        // but not on mount paths, access modes or online/offline status.
        let same_coverage: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM storages WHERE id = ?1
                AND media_type = ?2 AND tier = ?3 AND priority = ?4
                AND failure_domain IS COALESCE(?5, failure_domain)
                AND backup_domain IS ?6)",
            params![storage.id, storage.media.as_str(), storage.tier.as_str(),
                    priority, storage.failure_domain, storage.backup_domain],
            |r| r.get(0),
        )?;
        let changed = tx.execute(
            "INSERT INTO storages (
                id, root_path, media_type, tier, priority, volume_id, access_mode, backup_mode,
                status, failure_domain, backup_domain, last_seen_at, created_at, updated_at
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13)
             ON CONFLICT(id) DO UPDATE SET
               root_path = excluded.root_path,
               media_type = excluded.media_type,
               tier = excluded.tier,
               priority = excluded.priority,
               volume_id = COALESCE(excluded.volume_id, storages.volume_id),
               access_mode = excluded.access_mode,
               backup_mode = excluded.backup_mode,
               status = excluded.status,
               failure_domain = COALESCE(excluded.failure_domain, storages.failure_domain),
               backup_domain = excluded.backup_domain,
               last_seen_at = COALESCE(excluded.last_seen_at, storages.last_seen_at),
               updated_at = excluded.updated_at
             WHERE storages.root_path IS NOT excluded.root_path
                OR storages.media_type IS NOT excluded.media_type
                OR storages.tier IS NOT excluded.tier
                OR storages.priority IS NOT excluded.priority
                OR storages.volume_id IS NOT COALESCE(excluded.volume_id, storages.volume_id)
                OR storages.access_mode IS NOT excluded.access_mode
                OR storages.backup_mode IS NOT excluded.backup_mode
                OR storages.status IS NOT excluded.status
                OR storages.failure_domain IS NOT COALESCE(excluded.failure_domain, storages.failure_domain)
                OR storages.backup_domain IS NOT excluded.backup_domain",
            params![
                storage.id,
                root_str,
                storage.media.as_str(),
                storage.tier.as_str(),
                priority,
                storage.volume_id,
                storage.access_mode.as_str(),
                storage.backup_mode.as_str(),
                status.as_str(),
                storage.failure_domain,
                storage.backup_domain,
                last_seen,
                now
            ],
        )?;

        if changed == 0 {
            tx.execute(
                "UPDATE storages SET last_seen_at = COALESCE(?1, last_seen_at), updated_at = ?2
                 WHERE id = ?3",
                params![last_seen, now, storage.id],
            )?;
        } else if same_coverage {
            advance_summaries(&tx, SummaryChange::StorageDisplay)?;
        } else {
            advance_summaries(&tx, SummaryChange::Placement)?;
        }
        tx.execute(
            "INSERT INTO storage_mounts (storage_id, host_id, root_path, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4)
             ON CONFLICT(storage_id, host_id) DO UPDATE SET
               root_path = excluded.root_path,
               updated_at = excluded.updated_at",
            params![storage.id, host_id, root_str, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Return the previously recorded `volume_id` for a storage, if any.
    pub fn get_storage_volume_id(&self, storage_id: &str) -> DbResult<Option<String>> {
        let res: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT volume_id FROM storages WHERE id = ?1",
                params![storage_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(res.flatten().filter(|s| !s.trim().is_empty()))
    }

    /// Update `storages.volume_id` when a marker is newly observed on disk.
    pub fn set_storage_volume_id(&self, storage_id: &str, volume_id: &str) -> DbResult<()> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "UPDATE storages SET volume_id = ?1, updated_at = ?2 WHERE id = ?3",
            params![volume_id, now, storage_id],
        )?;
        Ok(())
    }

    /// Check whether a content hash already exists in the catalog with at least one present file
    /// (O(log N) lookup via `UNIQUE(hash_algo, hash_hex)`), used by `wingpv ingest` to skip
    /// already-imported files from reused SD/CFexpress cards without creating duplicates.
    /// Load all distinct `byte_size` values currently present in the catalog for fast in-memory
    /// pre-filtering during parallel `ingest`.
    pub fn load_present_content_sizes(&self) -> DbResult<std::collections::HashSet<u64>> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT c.byte_size
             FROM contents c
             JOIN files f ON f.content_id = c.id
             WHERE f.presence = 'present'",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
        let mut set = std::collections::HashSet::new();
        for r in rows {
            let sz = r?;
            if sz >= 0 {
                set.insert(sz as u64);
            }
        }
        Ok(set)
    }

    /// Pre-filter via `idx_contents_size`: returns true if any present file
    /// in the catalog has the exact same `byte_size`. If false, a content-hash match is impossible.
    pub fn has_present_content_size(&self, byte_size: u64) -> DbResult<bool> {
        // Keep contents first in both probes. Without ANALYZE, SQLite can otherwise
        // walk every present file before ruling out a single size or partial hash.
        let mut stmt = self.conn.prepare_cached(
            "SELECT EXISTS(
                SELECT 1
                FROM contents c
                CROSS JOIN files f ON f.content_id = c.id
                WHERE c.byte_size = ?1
                  AND f.presence = 'present'
            )",
        )?;
        Ok(stmt.query_row([byte_size as i64], |r| r.get(0))?)
    }

    /// Check same-size candidates via `idx_contents_size`:
    /// returns true if any present catalog entry with `byte_size` either matches `partial_hash`
    /// or has `partial_hash IS NULL` (Fail Closed fallback to full hash).
    pub fn has_present_content_size_and_partial(
        &self,
        byte_size: u64,
        partial_hash: &str,
    ) -> DbResult<bool> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT EXISTS(
                SELECT 1
                FROM contents c
                CROSS JOIN files f ON f.content_id = c.id
                WHERE c.byte_size = ?1
                  AND (c.partial_hash = ?2 OR c.partial_hash IS NULL)
                  AND f.presence = 'present'
            )",
        )?;
        Ok(stmt.query_row(params![byte_size as i64, partial_hash], |r| r.get(0))?)
    }

    pub fn has_present_content_hash(
        &self,
        algo: HashAlgorithm,
        hash_hex: &str,
    ) -> DbResult<bool> {
        let exists: i64 = self.conn.query_row(
            "SELECT EXISTS(
                SELECT 1
                FROM contents c
                JOIN files f ON f.content_id = c.id
                WHERE c.hash_algo = ?1
                  AND c.hash_hex = ?2
                  AND f.presence = 'present'
            )",
            params![algo.as_str(), hash_hex],
            |r| r.get(0),
        )?;
        Ok(exists != 0)
    }

    pub fn start_scan_run(&self, storage_id: &str, mode: &str) -> DbResult<i64> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "INSERT INTO scan_runs (storage_id, started_at, mode, status) VALUES (?1, ?2, ?3, 'running')",
            params![storage_id, now, mode],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn finish_scan_run(&self, summary: &ScanRunSummary, message: Option<&str>) -> DbResult<()> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "UPDATE scan_runs SET
                finished_at = ?1,
                status = ?2,
                files_scanned = ?3,
                files_added = ?4,
                files_updated = ?5,
                files_skipped = ?6,
                files_missing = ?7,
                bytes_hashed = ?8,
                error_count = ?9,
                message = ?10
             WHERE id = ?11",
            params![
                now,
                summary.status,
                summary.files_scanned as i64,
                summary.files_added as i64,
                summary.files_updated as i64,
                summary.files_skipped as i64,
                summary.files_missing as i64,
                summary.bytes_hashed as i64,
                summary.error_count as i64,
                message,
                summary.scan_run_id,
            ],
        )?;
        Ok(())
    }

    pub fn scan_file_count(&self, storage_id: &str) -> DbResult<usize> {
        Ok(self.conn.query_row(
            "SELECT count(*) FROM files INDEXED BY idx_files_storage_presence
             WHERE storage_id = ?1 AND presence = 'present'
             AND role NOT IN ('deleted', 'trashed', 'quarantined')",
            [storage_id],
            |row| row.get(0),
        )?)
    }

    pub fn load_scan_index(&self, storage_id: &str) -> DbResult<ScanIndex> {
        // Read in rowid order within this storage, then sort the offsets
        // in place. Ordering by path in SQLite can cause random table reads.
        let mut stmt = self.conn.prepare(
            "SELECT id, rel_path, byte_size, mtime_ns, content_id IS NOT NULL
             FROM files INDEXED BY idx_files_storage_presence
             WHERE storage_id = ?1 AND presence = 'present'
               AND role NOT IN ('deleted', 'trashed', 'quarantined')",
        )?;
        let mut rows = stmt.query([storage_id])?;
        let mut index = ScanIndex::default();
        while let Some(row) = rows.next()? {
            index.registered += 1;
            if !row.get::<_, bool>(4)? {
                continue; // A file without a Content must be processed again.
            }
            let start = index.paths.len();
            index.paths.push_str(&row.get::<_, String>(1)?);
            index.entries.push(ScanEntry {
                path: start..index.paths.len(),
                file_id: row.get(0)?,
                byte_size: row.get::<_, i64>(2)? as u64,
                mtime_ns: row.get(3)?,
            });
        }
        let paths = &index.paths;
        index.entries.sort_unstable_by(|a, b| paths[a.path.clone()].cmp(&paths[b.path.clone()]));
        Ok(index)
    }

    pub fn load_storage_file_index(
        &self,
        storage_id: &str,
    ) -> DbResult<HashMap<String, ExistingFileSig>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, rel_path, byte_size, mtime_ns, content_id, asset_id
             FROM files
             WHERE storage_id = ?1
               AND presence = 'present'
               AND role NOT IN ('deleted', 'trashed', 'quarantined')",
        )?;
        let rows = stmt.query_map(params![storage_id], |r| {
            let rel_path: String = r.get(1)?;
            let sig = ExistingFileSig {
                file_id: r.get(0)?,
                byte_size: r.get::<_, i64>(2)? as u64,
                mtime_ns: r.get(3)?,
                content_id: r.get(4)?,
                asset_id: r.get(5)?,
            };
            Ok((rel_path, sig))
        })?;

        let mut map = HashMap::new();
        for row in rows {
            let (k, v) = row?;
            map.insert(k, v);
        }
        Ok(map)
    }

    /// Updates existence check timestamp (`last_seen_at`) WITHOUT overwriting `last_verified_at`.
    pub fn touch_unchanged_files(&mut self, file_ids: &[i64], scan_run_id: i64) -> DbResult<()> {
        if file_ids.is_empty() {
            return Ok(());
        }
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;
        let mut restored = false;
        {
            // Including presence in SET rewrites every index containing it,
            // even for the common case of an already-present file.
            let mut stmt = tx.prepare_cached(
                "UPDATE files SET last_seen_scan_id = ?1, last_seen_at = ?2, updated_at = ?2
                 WHERE id = ?3 AND presence = 'present'",
            )?;
            let mut restore = tx.prepare_cached(
                "UPDATE files SET presence = 'present', last_seen_scan_id = ?1,
                    last_seen_at = ?2, updated_at = ?2 WHERE id = ?3",
            )?;
            for &fid in file_ids {
                if stmt.execute(params![scan_run_id, now, fid])? == 0 {
                    restored |= restore.execute(params![scan_run_id, now, fid])? > 0;
                }
            }
        }
        if restored {
            advance_summaries(&tx, SummaryChange::Placement)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn upsert_scanned_batch(
        &mut self,
        items: &[UpsertFileInput],
        scan_run_id: i64,
    ) -> DbResult<(u64, u64)> {
        if items.is_empty() {
            return Ok((0, 0));
        }

        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;
        let mut added = 0u64;
        let mut updated = 0u64;
        let mut placement_changed = false;
        let mut metadata_changed = false;
        let mut asset_created = false;

        for item in items {
            // 1. Upsert content by (hash_algo, hash_hex)
            tx.prepare_cached(
                "INSERT INTO contents (hash_algo, hash_hex, byte_size, partial_hash, media_kind, format, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(hash_algo, hash_hex) DO NOTHING",
            )?.execute(
                params![
                    item.hash_algo.as_str(),
                    item.hash_hex,
                    item.byte_size as i64,
                    item.partial_hash,
                    item.media_kind.as_str(),
                    item.format,
                    now,
                ],
            )?;

            let content_id: i64 = tx.prepare_cached(
                "SELECT id FROM contents WHERE hash_algo = ?1 AND hash_hex = ?2",
            )?.query_row(
                params![item.hash_algo.as_str(), item.hash_hex],
                |r| r.get(0),
            )?;

            // 2. Upsert content_metadata if available
            if let Some(meta) = item.metadata.as_ref() {
                tx.prepare_cached(
                    "INSERT INTO content_metadata (
                        content_id, extractor, captured_at, captured_subsec,
                        camera_make, camera_model, camera_serial,
                        lens_model_raw, lens_model,
                        focal_length_mm, focal_length_35mm, f_number,
                        shutter_speed_s, shutter_speed_str, iso, exposure_bias,
                        width, height, orientation, gps_lat, gps_lon,
                        duration_ms, fps, raw_json, extracted_at
                     ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
                        ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25
                     )
                     ON CONFLICT(content_id) DO UPDATE SET
                        extractor = excluded.extractor,
                        captured_at = COALESCE(excluded.captured_at, content_metadata.captured_at),
                        captured_subsec = COALESCE(excluded.captured_subsec, content_metadata.captured_subsec),
                        camera_make = COALESCE(excluded.camera_make, content_metadata.camera_make),
                        camera_model = COALESCE(excluded.camera_model, content_metadata.camera_model),
                        camera_serial = COALESCE(excluded.camera_serial, content_metadata.camera_serial),
                        lens_model_raw = COALESCE(excluded.lens_model_raw, content_metadata.lens_model_raw),
                        lens_model = COALESCE(excluded.lens_model, content_metadata.lens_model),
                        focal_length_mm = COALESCE(excluded.focal_length_mm, content_metadata.focal_length_mm),
                        focal_length_35mm = COALESCE(excluded.focal_length_35mm, content_metadata.focal_length_35mm),
                        f_number = COALESCE(excluded.f_number, content_metadata.f_number),
                        shutter_speed_s = COALESCE(excluded.shutter_speed_s, content_metadata.shutter_speed_s),
                        shutter_speed_str = COALESCE(excluded.shutter_speed_str, content_metadata.shutter_speed_str),
                        iso = COALESCE(excluded.iso, content_metadata.iso),
                        exposure_bias = COALESCE(excluded.exposure_bias, content_metadata.exposure_bias),
                        width = COALESCE(excluded.width, content_metadata.width),
                        height = COALESCE(excluded.height, content_metadata.height),
                        orientation = COALESCE(excluded.orientation, content_metadata.orientation),
                        gps_lat = COALESCE(excluded.gps_lat, content_metadata.gps_lat),
                        gps_lon = COALESCE(excluded.gps_lon, content_metadata.gps_lon),
                        duration_ms = COALESCE(excluded.duration_ms, content_metadata.duration_ms),
                        fps = COALESCE(excluded.fps, content_metadata.fps),
                        raw_json = COALESCE(excluded.raw_json, content_metadata.raw_json),
                        extracted_at = excluded.extracted_at",
                )?.execute(
                    params![
                        content_id,
                        meta.extractor,
                        meta.captured_at,
                        meta.captured_subsec,
                        meta.camera_make,
                        meta.camera_model,
                        meta.camera_serial,
                        meta.lens_model_raw,
                        meta.lens_model,
                        meta.focal_length_mm,
                        meta.focal_length_35mm,
                        meta.f_number,
                        meta.shutter_speed_s,
                        meta.shutter_speed_str,
                        meta.iso,
                        meta.exposure_bias,
                        meta.width,
                        meta.height,
                        meta.orientation,
                        meta.gps_lat,
                        meta.gps_lon,
                        meta.duration_ms,
                        meta.fps,
                        meta.raw_json,
                        now,
                    ],
                )?;
            }

            // 3. Resolve asset_id:
            //    - Sidecars (`.xmp`, `.thm`) NEVER create standalone logical assets; they link
            //      to an unambiguous parent asset in the same directory if already present (or stay
            //      NULL until `link_sidecar_files` runs at the end of the scan).
            //    - Media files reuse an existing asset for the same content (e.g. NAS backup) or
            //      perform O(1) indexed in-batch RAW+JPEG pairing.
            let asset_id: Option<i64> = if item.role == FileRole::Sidecar {
                find_in_batch_sidecar_parent_asset(&tx, item, content_id)?
            } else {
                let mut existing_asset_id: Option<i64> = tx.prepare_cached(
                    "SELECT asset_id FROM files WHERE content_id = ?1 AND asset_id IS NOT NULL LIMIT 1",
                )?.query_row(params![content_id], |r| r.get(0)).optional()?;

                if existing_asset_id.is_none() {
                    existing_asset_id = find_in_batch_raw_jpeg_asset(&tx, item)?;
                }

                let resolved = if let Some(aid) = existing_asset_id {
                    if let Some(meta) = item.metadata.as_ref() {
                        // Missing values retain the stored metadata. Only advance
                        // the asset timestamp when at least one value changes.
                        metadata_changed |= tx.prepare_cached(
                            "UPDATE assets SET
                                captured_at = COALESCE(?1, captured_at),
                                captured_subsec = COALESCE(?2, captured_subsec),
                                camera_make = COALESCE(?3, camera_make),
                                camera_model = COALESCE(?4, camera_model),
                                camera_serial = COALESCE(?5, camera_serial),
                                lens_model_raw = COALESCE(?6, lens_model_raw),
                                lens_model = COALESCE(?7, lens_model),
                                focal_length_mm = COALESCE(?8, focal_length_mm),
                                focal_length_35mm = COALESCE(?9, focal_length_35mm),
                                f_number = COALESCE(?10, f_number),
                                shutter_speed_s = COALESCE(?11, shutter_speed_s),
                                shutter_speed_str = COALESCE(?12, shutter_speed_str),
                                iso = COALESCE(?13, iso),
                                exposure_bias = COALESCE(?14, exposure_bias),
                                width = COALESCE(?15, width),
                                height = COALESCE(?16, height),
                                orientation = COALESCE(?17, orientation),
                                gps_lat = COALESCE(?18, gps_lat),
                                gps_lon = COALESCE(?19, gps_lon),
                                duration_ms = COALESCE(?20, duration_ms),
                                fps = COALESCE(?21, fps),
                                updated_at = ?22
                             WHERE id = ?23 AND (
                                (?1 IS NOT NULL AND ?1 IS NOT captured_at) OR
                                (?2 IS NOT NULL AND ?2 IS NOT captured_subsec) OR
                                (?3 IS NOT NULL AND ?3 IS NOT camera_make) OR
                                (?4 IS NOT NULL AND ?4 IS NOT camera_model) OR
                                (?5 IS NOT NULL AND ?5 IS NOT camera_serial) OR
                                (?6 IS NOT NULL AND ?6 IS NOT lens_model_raw) OR
                                (?7 IS NOT NULL AND ?7 IS NOT lens_model) OR
                                (?8 IS NOT NULL AND ?8 IS NOT focal_length_mm) OR
                                (?9 IS NOT NULL AND ?9 IS NOT focal_length_35mm) OR
                                (?10 IS NOT NULL AND ?10 IS NOT f_number) OR
                                (?11 IS NOT NULL AND ?11 IS NOT shutter_speed_s) OR
                                (?12 IS NOT NULL AND ?12 IS NOT shutter_speed_str) OR
                                (?13 IS NOT NULL AND ?13 IS NOT iso) OR
                                (?14 IS NOT NULL AND ?14 IS NOT exposure_bias) OR
                                (?15 IS NOT NULL AND ?15 IS NOT width) OR
                                (?16 IS NOT NULL AND ?16 IS NOT height) OR
                                (?17 IS NOT NULL AND ?17 IS NOT orientation) OR
                                (?18 IS NOT NULL AND ?18 IS NOT gps_lat) OR
                                (?19 IS NOT NULL AND ?19 IS NOT gps_lon) OR
                                (?20 IS NOT NULL AND ?20 IS NOT duration_ms) OR
                                (?21 IS NOT NULL AND ?21 IS NOT fps)
                             )",
                        )?.execute(
                            params![
                                meta.captured_at.as_deref(),
                                meta.captured_subsec.as_deref(),
                                meta.camera_make.as_deref(),
                                meta.camera_model.as_deref(),
                                meta.camera_serial.as_deref(),
                                meta.lens_model_raw.as_deref(),
                                meta.lens_model.as_deref(),
                                meta.focal_length_mm,
                                meta.focal_length_35mm,
                                meta.f_number,
                                meta.shutter_speed_s,
                                meta.shutter_speed_str.as_deref(),
                                meta.iso,
                                meta.exposure_bias,
                                meta.width,
                                meta.height,
                                meta.orientation,
                                meta.gps_lat,
                                meta.gps_lon,
                                meta.duration_ms,
                                meta.fps,
                                now,
                                aid,
                            ],
                        )? > 0;
                    }
                    aid
                } else {
                    asset_created = true;
                    let public_id = Uuid::now_v7().to_string();
                    let meta = item.metadata.as_ref();
                    tx.prepare_cached(
                        "INSERT INTO assets (
                            public_id, captured_at, captured_subsec, camera_make, camera_model,
                            camera_serial, lens_model_raw, lens_model, focal_length_mm,
                            focal_length_35mm, f_number, shutter_speed_s, shutter_speed_str,
                            iso, exposure_bias, width, height, orientation, gps_lat, gps_lon,
                            duration_ms, fps, created_at, updated_at
                         ) VALUES (
                            ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                            ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?23
                         )",
                    )?.execute(
                        params![
                            public_id,
                            meta.and_then(|m| m.captured_at.as_deref()),
                            meta.and_then(|m| m.captured_subsec.as_deref()),
                            meta.and_then(|m| m.camera_make.as_deref()),
                            meta.and_then(|m| m.camera_model.as_deref()),
                            meta.and_then(|m| m.camera_serial.as_deref()),
                            meta.and_then(|m| m.lens_model_raw.as_deref()),
                            meta.and_then(|m| m.lens_model.as_deref()),
                            meta.and_then(|m| m.focal_length_mm),
                            meta.and_then(|m| m.focal_length_35mm),
                            meta.and_then(|m| m.f_number),
                            meta.and_then(|m| m.shutter_speed_s),
                            meta.and_then(|m| m.shutter_speed_str.as_deref()),
                            meta.and_then(|m| m.iso),
                            meta.and_then(|m| m.exposure_bias),
                            meta.and_then(|m| m.width),
                            meta.and_then(|m| m.height),
                            meta.and_then(|m| m.orientation),
                            meta.and_then(|m| m.gps_lat),
                            meta.and_then(|m| m.gps_lon),
                            meta.and_then(|m| m.duration_ms),
                            meta.and_then(|m| m.fps),
                            now,
                        ],
                    )?;
                    tx.last_insert_rowid()
                };
                Some(resolved)
            };

            // 4. Upsert physical file record (sets both last_seen_at and last_verified_at since content was hashed)
            // A verified file still needs fresh timestamps. Keep indexed columns
            // out of SET when their effective values did not change.
            let existing = tx.prepare_cached(
                "SELECT id, (file_name, file_stem, ext, byte_size, mtime_ns, ctime_ns,
                             content_id, asset_id, role, presence)
                         IS (?3, ?4, ?5, ?6, ?7, ?8, ?9, COALESCE(asset_id, ?10), ?11, 'present')
                 FROM files WHERE storage_id = ?1 AND rel_path = ?2",
            )?.query_row(
                params![
                    item.storage_id, item.rel_path, item.file_name, item.file_stem,
                    item.ext, item.byte_size as i64, item.mtime_ns, item.ctime_ns,
                    content_id, asset_id, item.role.as_str(),
                ],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, bool>(1)?)),
            ).optional()?;

            if let Some((id, true)) = existing {
                tx.prepare_cached(
                    "UPDATE files SET last_seen_scan_id = ?1, last_seen_at = ?2,
                         last_verified_at = ?2, updated_at = ?2 WHERE id = ?3",
                )?.execute(params![scan_run_id, now, id])?;
                updated += 1;
            } else if let Some((id, false)) = existing {
                placement_changed = true;
                tx.prepare_cached(
                    "UPDATE files SET
                        file_name = ?1,
                        file_stem = ?2,
                        ext = ?3,
                        byte_size = ?4,
                        mtime_ns = ?5,
                        ctime_ns = ?6,
                        content_id = ?7,
                        asset_id = COALESCE(asset_id, ?8),
                        role = ?9,
                        presence = 'present',
                        last_seen_scan_id = ?10,
                        last_seen_at = ?11,
                        last_verified_at = ?11,
                        updated_at = ?11
                     WHERE id = ?12",
                )?.execute(
                    params![
                        item.file_name,
                        item.file_stem,
                        item.ext,
                        item.byte_size as i64,
                        item.mtime_ns,
                        item.ctime_ns,
                        content_id,
                        asset_id,
                        item.role.as_str(),
                        scan_run_id,
                        now,
                        id,
                    ],
                )?;
                updated += 1;
            } else {
                tx.prepare_cached(
                    "INSERT INTO files (
                        storage_id, rel_path, file_name, file_stem, ext,
                        byte_size, mtime_ns, ctime_ns, content_id, asset_id,
                        role, presence, last_seen_scan_id, last_seen_at, last_verified_at,
                        created_at, updated_at
                     ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'present', ?12, ?13, ?13, ?13, ?13
                     )",
                )?.execute(
                    params![
                        item.storage_id,
                        item.rel_path,
                        item.file_name,
                        item.file_stem,
                        item.ext,
                        item.byte_size as i64,
                        item.mtime_ns,
                        item.ctime_ns,
                        content_id,
                        asset_id,
                        item.role.as_str(),
                        scan_run_id,
                        now,
                    ],
                )?;
                added += 1;
            }
        }

        placement_changed |= added > 0;
        if asset_created || (placement_changed && metadata_changed) {
            bump_catalog_generation_conn(&tx)?;
        } else if placement_changed {
            advance_summaries(&tx, SummaryChange::Placement)?;
        } else if metadata_changed {
            advance_summaries(&tx, SummaryChange::Metadata)?;
        }
        tx.commit()?;
        Ok((added, updated))
    }

    pub fn mark_unseen_as_missing(&self, storage_id: &str, scan_run_id: i64) -> DbResult<u64> {
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.unchecked_transaction()?;
        let n = tx.execute(
            "UPDATE files SET presence = 'missing', updated_at = ?1
             WHERE storage_id = ?2 AND presence = 'present'
               AND (last_seen_scan_id IS NULL OR last_seen_scan_id != ?3)",
            params![now, storage_id, scan_run_id],
        )?;
        if n > 0 {
            advance_summaries(&tx, SummaryChange::Placement)?;
        }
        tx.commit()?;
        Ok(n as u64)
    }

    /// Pair high-confidence RAW + JPEG/HEIF files within a storage into a single logical Asset.
    ///
    /// Rules (Fail Closed / never merge when ambiguous):
    /// - Same directory OR sibling `RAW` / `JPEG` (`JPG`) directories under the same parent.
    /// - Case-insensitive `file_stem` match.
    /// - Both files have non-null identical `captured_at`.
    /// - If both have `camera_model`, `camera_serial`, or `captured_subsec`, they must match.
    /// - Exactly 1 RAW asset and 1 Image asset must match for a given bucket; otherwise skipped.
    pub fn pair_raw_jpeg_assets(&mut self, storage_id: &str) -> DbResult<PairReport> {
        #[derive(Debug, Clone)]
        struct Candidate {
            asset_id: i64,
            media_kind: String,
            captured_at: Option<String>,
            captured_subsec: Option<String>,
            camera_model: Option<String>,
            camera_serial: Option<String>,
            priority_score: i64,
        }

        // Keep the structural scan, metadata reads and merges on one snapshot.
        let tx = self.conn.transaction()?;
        let mut buckets: HashMap<(String, String), (Vec<Candidate>, Vec<Candidate>)> = HashMap::new();
        {
            let ids = pairing_candidate_ids(&tx, storage_id)?;
            let source = if ids.is_some() { "f.id = ?1" } else { "f.storage_id = ?1" };
            let mut stmt = tx.prepare(&format!(
                "SELECT f.asset_id, c.media_kind, f.rel_path, f.file_stem,
                        a.captured_at, a.captured_subsec, a.camera_model, a.camera_serial,
                        (CASE WHEN a.rating > 0 OR a.pick_status != 'unreviewed' OR a.is_favorite != 0 OR a.hot_pinned != 0 THEN 1 ELSE 0 END)
                 FROM files f
                 JOIN contents c ON c.id = f.content_id
                 JOIN assets a ON a.id = f.asset_id
                 WHERE {source}
                   AND f.presence = 'present'
                   AND c.media_kind IN ('raw', 'image')",
            ))?;
            let mut collect = |mut rows: rusqlite::Rows<'_>| -> DbResult<()> {
                while let Some(r) = rows.next()? {
                    let cand = Candidate {
                        asset_id: r.get(0)?,
                        media_kind: r.get(1)?,
                        captured_at: r.get(4)?,
                        captured_subsec: r.get(5)?,
                        camera_model: r.get(6)?,
                        camera_serial: r.get(7)?,
                        priority_score: r.get(8)?,
                    };
                    let folder_key = pairing_folder_key(&r.get::<_, String>(2)?, &cand.media_kind);
                    let stem_key = r.get::<_, String>(3)?.to_ascii_lowercase();
                    let entry = buckets.entry((folder_key, stem_key)).or_default();
                    if cand.media_kind == "raw" {
                        entry.0.push(cand);
                    } else {
                        entry.1.push(cand);
                    }
                }
                Ok(())
            };
            if let Some(ids) = ids {
                for id in ids {
                    collect(stmt.query([id])?)?;
                }
            } else {
                collect(stmt.query([storage_id])?)?;
            }
        }

        let mut report = PairReport::default();
        let mut merges: Vec<(i64, i64)> = Vec::new(); // (keep_asset_id, absorb_asset_id)

        for (_key, (raws, images)) in buckets {
            if raws.is_empty() || images.is_empty() {
                continue;
            }
            // Must be unambiguous 1-to-1 within this folder+stem bucket
            if raws.len() != 1 || images.len() != 1 {
                report.ambiguous_skipped += 1;
                continue;
            }
            let r = &raws[0];
            let i = &images[0];
            if r.asset_id == i.asset_id {
                continue; // Already merged
            }

            // Require non-null identical captured_at
            let (Some(r_dt), Some(i_dt)) = (&r.captured_at, &i.captured_at) else {
                report.ambiguous_skipped += 1;
                continue;
            };
            if r_dt != i_dt {
                report.ambiguous_skipped += 1;
                continue;
            }

            // If both sides have camera_model / camera_serial / captured_subsec, they must match
            if !opt_eq_ci_if_both(&r.camera_model, &i.camera_model)
                || !opt_serial_eq_if_both(&r.camera_serial, &i.camera_serial)
                || !opt_subsec_eq_if_both(&r.captured_subsec, &i.captured_subsec)
            {
                report.ambiguous_skipped += 1;
                continue;
            }

            // Prefer asset with user curation (rating/pick/favorite/pin), then smaller id for determinism
            let (keep, absorb) = if r.priority_score > i.priority_score
                || (r.priority_score == i.priority_score && r.asset_id < i.asset_id)
            {
                (r.asset_id, i.asset_id)
            } else {
                (i.asset_id, r.asset_id)
            };
            merges.push((keep, absorb));
        }

        if merges.is_empty() {
            return Ok(report);
        }

        let now = Utc::now().to_rfc3339();
        for (keep, absorb) in merges {
            // Backfill any NULL metadata on the surviving asset from the absorbed asset
            tx.execute(
                "UPDATE assets SET
                    captured_at = COALESCE(captured_at, (SELECT captured_at FROM assets WHERE id = ?2)),
                    captured_subsec = COALESCE(captured_subsec, (SELECT captured_subsec FROM assets WHERE id = ?2)),
                    camera_make = COALESCE(camera_make, (SELECT camera_make FROM assets WHERE id = ?2)),
                    camera_model = COALESCE(camera_model, (SELECT camera_model FROM assets WHERE id = ?2)),
                    camera_serial = COALESCE(camera_serial, (SELECT camera_serial FROM assets WHERE id = ?2)),
                    lens_model_raw = COALESCE(lens_model_raw, (SELECT lens_model_raw FROM assets WHERE id = ?2)),
                    lens_model = COALESCE(lens_model, (SELECT lens_model FROM assets WHERE id = ?2)),
                    focal_length_mm = COALESCE(focal_length_mm, (SELECT focal_length_mm FROM assets WHERE id = ?2)),
                    focal_length_35mm = COALESCE(focal_length_35mm, (SELECT focal_length_35mm FROM assets WHERE id = ?2)),
                    f_number = COALESCE(f_number, (SELECT f_number FROM assets WHERE id = ?2)),
                    shutter_speed_s = COALESCE(shutter_speed_s, (SELECT shutter_speed_s FROM assets WHERE id = ?2)),
                    shutter_speed_str = COALESCE(shutter_speed_str, (SELECT shutter_speed_str FROM assets WHERE id = ?2)),
                    iso = COALESCE(iso, (SELECT iso FROM assets WHERE id = ?2)),
                    exposure_bias = COALESCE(exposure_bias, (SELECT exposure_bias FROM assets WHERE id = ?2)),
                    width = COALESCE(width, (SELECT width FROM assets WHERE id = ?2)),
                    height = COALESCE(height, (SELECT height FROM assets WHERE id = ?2)),
                    orientation = COALESCE(orientation, (SELECT orientation FROM assets WHERE id = ?2)),
                    gps_lat = COALESCE(gps_lat, (SELECT gps_lat FROM assets WHERE id = ?2)),
                    gps_lon = COALESCE(gps_lon, (SELECT gps_lon FROM assets WHERE id = ?2)),
                    updated_at = ?3
                 WHERE id = ?1",
                params![keep, absorb, now],
            )?;

            // Re-point all files (across all storages, including NAS backups) from absorb -> keep
            tx.execute(
                "UPDATE files SET asset_id = ?1, updated_at = ?3 WHERE asset_id = ?2",
                params![keep, absorb, now],
            )?;

            // Re-point audit journal, quarantine & trash records so FK constraints and Asset identity stay intact
            tx.execute(
                "UPDATE operation_journal SET asset_id = ?1 WHERE asset_id = ?2",
                params![keep, absorb],
            )?;
            tx.execute(
                "UPDATE quarantine_records SET asset_id = ?1 WHERE asset_id = ?2",
                params![keep, absorb],
            )?;
            tx.execute(
                "UPDATE trash_records SET asset_id = ?1 WHERE asset_id = ?2",
                params![keep, absorb],
            )?;

            // Delete the absorbed asset only if nothing still references it
            tx.execute(
                "DELETE FROM assets
                 WHERE id = ?1
                   AND NOT EXISTS (SELECT 1 FROM files WHERE asset_id = ?1)
                   AND NOT EXISTS (SELECT 1 FROM operation_journal WHERE asset_id = ?1)
                   AND NOT EXISTS (SELECT 1 FROM quarantine_records WHERE asset_id = ?1)
                   AND NOT EXISTS (SELECT 1 FROM trash_records WHERE asset_id = ?1)",
                params![absorb],
            )?;

            report.pairs_merged += 1;
        }
        if report.pairs_merged > 0 {
            advance_summaries(&tx, SummaryChange::AssetMerge)?;
        }
        tx.commit()?;

        Ok(report)
    }

    /// Link unattached sidecar files (`.xmp`, `.thm`) within a storage to their parent logical Asset
    /// in the same directory.
    ///
    /// Rules (Fail Closed):
    /// - Same directory (case-insensitive on Windows).
    /// - Case-insensitive match between `sidecar_parent_stem(sidecar.file_name)` and parent `file_stem`.
    /// - Links when all matching parent files resolve to exactly ONE distinct `asset_id`
    ///   (e.g. a single RAW/Video or a paired RAW+JPEG sharing the same `asset_id`).
    /// - For `.thm` sidecars specifically, when multiple distinct `asset_id`s share the stem
    ///   (e.g. camera-original `MVI_4687.MOV` alongside transcoded `MVI_4687.mp4`), prefer
    ///   camera-original non-exported formats (RAW, `.mov`, `.avi`) if they resolve to a unique
    ///   `asset_id`.
    /// - Orphaned or still-ambiguous sidecars remain `asset_id = NULL` (never creating bogus Assets).
    pub fn link_sidecar_files(&mut self, storage_id: &str) -> DbResult<SidecarLinkReport> {
        let unlinked: Vec<(i64, String, String, String, Option<i64>)> = {
            let mut stmt = self.conn.prepare(
                "SELECT id, rel_path, file_name, ext, content_id
                 FROM files
                 WHERE storage_id = ?1
                   AND presence = 'present'
                   AND role = 'sidecar'
                   AND asset_id IS NULL",
            )?;
            let rows = stmt.query_map(params![storage_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            out
        };

        if unlinked.is_empty() {
            return Ok(SidecarLinkReport::default());
        }

        // Index parent assets by (dir_key, lowercase_stem) -> SidecarParentBucket
        let mut parent_map: HashMap<(String, String), SidecarParentBucket> = HashMap::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT rel_path, file_stem, asset_id, ext, role
                 FROM files
                 WHERE storage_id = ?1
                   AND presence = 'present'
                   AND role != 'sidecar'
                   AND asset_id IS NOT NULL",
            )?;
            let rows = stmt.query_map(params![storage_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })?;
            for row in rows {
                let (rel_path, stem, aid, ext, role) = row?;
                let key = (dir_key(&rel_path), stem.to_ascii_lowercase());
                parent_map.entry(key).or_default().record(aid, &ext, &role);
            }
        }

        // Resolve candidate parent for each unlinked sidecar first, and collect content_ids
        let mut resolved: Vec<(i64, String, Option<i64>, Option<i64>)> =
            Vec::with_capacity(unlinked.len());
        let mut content_ids: HashSet<i64> = HashSet::new();
        for (file_id, rel_path, file_name, sidecar_ext, content_id) in unlinked {
            let candidate = sidecar_parent_stem(&file_name).and_then(|parent_stem| {
                let key = (dir_key(&rel_path), parent_stem.to_ascii_lowercase());
                parent_map
                    .get(&key)
                    .and_then(|bucket| bucket.resolve_for_sidecar(&sidecar_ext))
            });
            if candidate.is_some() {
                if let Some(cid) = content_id {
                    content_ids.insert(cid);
                }
            }
            resolved.push((file_id, rel_path, content_id, candidate));
        }

        // Load existing non-null asset_ids across ALL storages for any involved content_id
        // so linking a sidecar copy can never split one content across multiple Assets.
        let mut existing_by_content: HashMap<i64, Vec<i64>> = HashMap::new();
        if !content_ids.is_empty() {
            let mut stmt = self.conn.prepare(
                "SELECT DISTINCT asset_id
                 FROM files
                 WHERE content_id = ?1
                   AND asset_id IS NOT NULL
                 ORDER BY asset_id ASC",
            )?;
            for cid in content_ids {
                let aids: Vec<i64> = stmt
                    .query_map(params![cid], |r| r.get::<_, i64>(0))?
                    .collect::<Result<_, _>>()?;
                if !aids.is_empty() {
                    existing_by_content.insert(cid, aids);
                }
            }
        }

        // Also detect intra-call conflicts when two unlinked copies of the same content_id
        // in this storage resolve to different candidate asset_ids.
        let mut planned_by_content: HashMap<i64, Option<i64>> = HashMap::new();
        for &(_, _, content_id, candidate) in &resolved {
            if let (Some(cid), Some(cand_aid)) = (content_id, candidate) {
                planned_by_content
                    .entry(cid)
                    .and_modify(|slot| {
                        if *slot != Some(cand_aid) {
                            *slot = None;
                        }
                    })
                    .or_insert(Some(cand_aid));
            }
        }

        let mut updates: Vec<(i64, i64)> = Vec::new(); // (file_id, parent_asset_id)
        let mut report = SidecarLinkReport::default();

        for (file_id, rel_path, content_id, candidate) in resolved {
            let Some(parent_aid) = candidate else {
                report.unmatched_or_ambiguous += 1;
                continue;
            };
            if let Some(cid) = content_id {
                let mut conflicting: Vec<i64> = existing_by_content
                    .get(&cid)
                    .cloned()
                    .unwrap_or_default();
                let existing_conflict = conflicting.iter().any(|&aid| aid != parent_aid);
                let intra_conflict = matches!(planned_by_content.get(&cid), Some(None));
                if existing_conflict || intra_conflict {
                    if intra_conflict && !conflicting.contains(&parent_aid) {
                        conflicting.push(parent_aid);
                        conflicting.sort_unstable();
                    }
                    report.unmatched_or_ambiguous += 1;
                    report.conflicts.push(SidecarConflict {
                        file_id,
                        storage_id: storage_id.to_string(),
                        rel_path,
                        candidate_asset_id: parent_aid,
                        existing_asset_ids: conflicting,
                    });
                    continue;
                }
            }
            updates.push((file_id, parent_aid));
        }

        if updates.is_empty() {
            return Ok(report);
        }

        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "UPDATE files SET asset_id = ?1, updated_at = ?2 WHERE id = ?3 AND asset_id IS NULL",
            )?;
            for (file_id, parent_aid) in updates {
                let n = stmt.execute(params![parent_aid, now, file_id])?;
                report.linked += n as u64;
            }
        }
        if report.linked > 0 {
            advance_summaries(&tx, SummaryChange::SidecarLink)?;
        }
        tx.commit()?;

        Ok(report)
    }

    /// Read-only planner for linking retouched/exported JPEG derivatives to their original
    /// logical Asset (cross-storage, preserving original Asset ID, Fail Closed on ambiguity).
    ///
    /// Rules:
    /// - Hard compatibility filters (any conflict disqualifies a candidate):
    ///   - Exact identical non-empty `captured_at` (year 1970..=2999).
    ///   - If both sides have `camera_model`, they must match (case-insensitive).
    ///     If the exported JPEG stripped EXIF camera info (`None`), it stays eligible.
    ///   - If both sides have `camera_serial`, they must match ignoring leading `'0'`s.
    ///   - If both sides have `captured_subsec`, they must match ignoring trailing `'0'`s.
    /// - Phase 1 (JPEG-only -> RAW-backed Original Asset), deterministic cascade:
    ///   1. `timestamp+stem`: exactly 1 compatible RAW whose stem matches/is contained cleanly in JPEG stem.
    ///   2. `timestamp+subsec`: JPEG has `captured_subsec` and exactly 1 compatible RAW matches it.
    ///   3. `timestamp_unique`: exactly 1 compatible RAW exists in the entire catalog at that second.
    ///   4. `timestamp+exposure`: burst tie-breaker requiring exact match on focal/f-number/shutter/ISO.
    ///   5. Otherwise skipped as `ambiguous_skipped` (never guesses).
    /// - Phase 2 (optional, `include_jpeg_to_jpeg`): remaining JPEG-only -> JPEG-only Asset at the same
    ///   `captured_at` when compatible AND stem-related, preferring curated / non-derivative / higher-res anchor.
    pub fn plan_derivative_jpegs(
        &self,
        opts: &DerivativeLinkOptions,
    ) -> DbResult<DerivativeLinkReport> {
        #[derive(Debug, Clone)]
        struct FileBrief {
            file_id: i64,
            storage_id: String,
            rel_path: String,
            file_stem: String,
            format: String,
            media_kind: String,
            byte_size: i64,
        }

        #[derive(Debug, Clone)]
        struct AssetBrief {
            asset_id: i64,
            captured_at: String,
            captured_subsec: Option<String>,
            camera_model: Option<String>,
            camera_serial: Option<String>,
            focal_length_mm: Option<f64>,
            f_number: Option<f64>,
            shutter_speed_str: Option<String>,
            iso: Option<i64>,
            pixel_area: i64,
            duration_ms: Option<i64>,
            has_curation: bool,
            has_raw: bool,
            has_jpeg: bool,
            has_video: bool,
            files: Vec<FileBrief>,
        }

        let is_valid_captured_at = |ts: &str| -> bool {
            ts.len() >= 19 && &ts[..4] >= "1970" && &ts[..4] <= "2999"
        };

        let mut files_by_asset: HashMap<i64, Vec<FileBrief>> = HashMap::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT f.id, f.asset_id, f.storage_id, f.rel_path, f.file_stem,
                        COALESCE(c.format, ''), COALESCE(c.media_kind, ''), f.byte_size
                 FROM files f
                 LEFT JOIN contents c ON c.id = f.content_id
                 WHERE f.presence = 'present'
                   AND f.asset_id IS NOT NULL
                   AND f.role != 'sidecar'",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(1)?,
                    FileBrief {
                        file_id: r.get(0)?,
                        storage_id: r.get(2)?,
                        rel_path: r.get(3)?,
                        file_stem: r.get(4)?,
                        format: r.get(5)?,
                        media_kind: r.get(6)?,
                        byte_size: r.get(7)?,
                    },
                ))
            })?;
            for row in rows {
                let (aid, fb) = row?;
                files_by_asset.entry(aid).or_default().push(fb);
            }
        }

        let mut raw_by_ts: HashMap<String, Vec<AssetBrief>> = HashMap::new();
        let mut dng_only: Vec<AssetBrief> = Vec::new();
        let mut jpg_only: Vec<AssetBrief> = Vec::new();
        let mut video_only: Vec<AssetBrief> = Vec::new();

        {
            let mut stmt = self.conn.prepare(
                "SELECT id, captured_at, captured_subsec, camera_model, camera_serial,
                        focal_length_mm, f_number, shutter_speed_str, iso, width, height,
                        duration_ms,
                        (CASE WHEN rating > 0 OR pick_status != 'unreviewed' OR is_favorite != 0 OR hot_pinned != 0 THEN 1 ELSE 0 END)
                 FROM assets",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<f64>>(5)?,
                    r.get::<_, Option<f64>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, Option<i64>>(8)?,
                    r.get::<_, Option<i64>>(9)?,
                    r.get::<_, Option<i64>>(10)?,
                    r.get::<_, Option<i64>>(11)?,
                    r.get::<_, i64>(12)? != 0,
                ))
            })?;
            for row in rows {
                let (
                    asset_id,
                    captured_at_opt,
                    captured_subsec,
                    camera_model,
                    camera_serial,
                    focal_length_mm,
                    f_number,
                    shutter_speed_str,
                    iso,
                    width,
                    height,
                    duration_ms,
                    has_curation,
                ) = row?;
                let Some(mut files) = files_by_asset.remove(&asset_id) else {
                    continue;
                };
                files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path).then_with(|| a.file_id.cmp(&b.file_id)));
                let has_raw = files.iter().any(|f| f.media_kind == "raw");
                let has_non_dng_raw = files
                    .iter()
                    .any(|f| f.media_kind == "raw" && !f.format.eq_ignore_ascii_case("dng"));
                let has_dng = files
                    .iter()
                    .any(|f| f.format.eq_ignore_ascii_case("dng"));
                let has_jpeg = files.iter().any(|f| f.format == "jpeg");
                let has_video = files.iter().any(|f| f.media_kind == "video");
                let captured_at = captured_at_opt.unwrap_or_default();
                let valid_ts = is_valid_captured_at(&captured_at);
                if !has_video && !valid_ts {
                    continue;
                }
                let pixel_area = width.unwrap_or(0).saturating_mul(height.unwrap_or(0));
                let brief = AssetBrief {
                    asset_id,
                    captured_at: captured_at.clone(),
                    captured_subsec,
                    camera_model,
                    camera_serial,
                    focal_length_mm,
                    f_number,
                    shutter_speed_str,
                    iso,
                    pixel_area,
                    duration_ms,
                    has_curation,
                    has_raw,
                    has_jpeg,
                    has_video,
                    files,
                };
                if has_non_dng_raw && valid_ts {
                    raw_by_ts.entry(captured_at).or_default().push(brief);
                } else if has_dng && !brief.has_video && valid_ts {
                    dng_only.push(brief);
                } else if brief.has_jpeg && !brief.has_video && valid_ts {
                    jpg_only.push(brief);
                } else if brief.has_video && !brief.has_raw && !brief.has_jpeg {
                    video_only.push(brief);
                }
            }
        }

        // Classify DNG-only assets safely:
        // - If a non-DNG RAW original (CR3/CR2/NEF/ARW/etc.) exists at the same `captured_at`,
        //   OR the DNG stem carries a Lightroom/ACR Enhanced suffix (`-Enhanced-NR`, `-強化-NR`, etc.),
        //   treat it as a derivative candidate (Phase 1 RAW-anchored linking only).
        // - Otherwise keep it in `raw_by_ts` as a native camera DNG original (e.g. Leica / Ricoh / DJI).
        for dng in dng_only {
            let has_enhanced_suffix = dng
                .files
                .iter()
                .any(|f| is_enhanced_dng_stem(&f.file_stem));
            if raw_by_ts.contains_key(&dng.captured_at) || has_enhanced_suffix {
                jpg_only.push(dng);
            } else {
                raw_by_ts
                    .entry(dng.captured_at.clone())
                    .or_default()
                    .push(dng);
            }
        }

        // Sort deterministically by asset_id
        jpg_only.sort_by_key(|a| a.asset_id);
        for v in raw_by_ts.values_mut() {
            v.sort_by_key(|a| a.asset_id);
        }

        let is_compatible = |j: &AssetBrief, r: &AssetBrief| -> bool {
            opt_eq_ci_if_both(&j.camera_model, &r.camera_model)
                && opt_serial_eq_if_both(&j.camera_serial, &r.camera_serial)
                && opt_subsec_eq_if_both(&j.captured_subsec, &r.captured_subsec)
                && !has_conflicting_camera_frame_stems(
                    j.files.iter().map(|f| f.file_stem.as_str()),
                    r.files.iter().map(|f| f.file_stem.as_str()),
                )
        };

        let date_from = opts.captured_from.as_deref().map(|raw| {
            let s = raw.trim();
            match s.len() {
                4 => format!("{s}-01-01T00:00:00"),
                7 => format!("{s}-01T00:00:00"),
                10 => format!("{s}T00:00:00"),
                _ => s.to_string(),
            }
        });
        let date_to = opts.captured_to.as_deref().map(|raw| {
            let s = raw.trim();
            match s.len() {
                4 => format!("{s}-12-31T23:59:59"),
                7 => format!("{s}-31T23:59:59"),
                10 => format!("{s}T23:59:59"),
                _ => s.to_string(),
            }
        });
        let compiled_path_regex = opts
            .path_regex
            .as_deref()
            .map(compile_path_regex)
            .transpose()?;
        let in_storage_scope = |j: &AssetBrief| -> bool {
            if let Some(ref f) = date_from {
                if j.captured_at.as_str() < f.as_str() {
                    return false;
                }
            }
            if let Some(ref t) = date_to {
                if j.captured_at.as_str() > t.as_str() {
                    return false;
                }
            }
            j.files.iter().any(|f| {
                let storage_ok = match &opts.storage_id {
                    Some(sid) => f.storage_id == *sid,
                    None => true,
                };
                storage_ok
                    && matches_rel_path_filter_with_regex(
                        &f.rel_path,
                        opts.path_prefix.as_deref(),
                        opts.path_contains.as_deref(),
                        compiled_path_regex.as_ref(),
                    )
            })
        };

        let primary_path = |a: &AssetBrief| -> String {
            a.files
                .iter()
                .find(|f| f.media_kind == "raw")
                .or_else(|| a.files.first())
                .map(|f| f.rel_path.clone())
                .unwrap_or_default()
        };

        let evaluate_evidence = |cand: &AssetBrief,
                                 target: &AssetBrief,
                                 reason: &str|
         -> (DerivativeConfidence, String, Vec<String>, Vec<String>) {
            let is_j2j = reason.starts_with("jpeg_to_jpeg:");
            let is_wpv = reason == "wpv_asset_id";
            let is_unique = reason == "timestamp_unique";

            // `is_compatible` already guaranteed no conflicts whenever both sides are present.
            let serial_matched = cand.camera_serial.is_some() && target.camera_serial.is_some();
            let model_matched = cand.camera_model.is_some() && target.camera_model.is_some();
            let subsec_matched = normalize_subsec(cand.captured_subsec.as_deref()).is_some()
                && normalize_subsec(target.captured_subsec.as_deref()).is_some();
            let stem_matched = cand.files.iter().any(|cf| {
                target.files.iter().any(|tf| {
                    derivative_stem_matches(&cf.file_stem, &tf.file_stem)
                        || (is_j2j && derivative_stem_matches(&tf.file_stem, &cf.file_stem))
                })
            });
            let exposure_matched = cand.focal_length_mm.is_some()
                && target.focal_length_mm == cand.focal_length_mm
                && cand.f_number.is_some()
                && target.f_number == cand.f_number
                && cand.shutter_speed_str.is_some()
                && target.shutter_speed_str == cand.shutter_speed_str
                && cand.iso.is_some()
                && target.iso == cand.iso;

            let mut matched = Vec::new();
            if is_wpv {
                matched.push("wpv_id".to_string());
            }
            matched.push("ts".to_string());
            if serial_matched {
                matched.push("serial".to_string());
            }
            if subsec_matched {
                matched.push("subsec".to_string());
            }
            if model_matched {
                matched.push("model".to_string());
            }
            if stem_matched {
                matched.push("stem".to_string());
            }
            if exposure_matched {
                matched.push("exposure".to_string());
            }
            if is_unique {
                matched.push("unique".to_string());
            }

            let mut missing = Vec::new();
            if !serial_matched {
                missing.push("no-serial".to_string());
            }
            if !model_matched {
                missing.push("no-model".to_string());
            }

            let confidence = if is_wpv
                || serial_matched
                || (subsec_matched && model_matched && stem_matched)
            {
                DerivativeConfidence::High
            } else if model_matched
                || (subsec_matched && stem_matched)
                || (exposure_matched && stem_matched)
            {
                DerivativeConfidence::Medium
            } else {
                DerivativeConfidence::Low
            };

            let prefix = if is_j2j { "j2j:" } else { "" };
            let evidence = if missing.is_empty() {
                format!("{prefix}{}", matched.join("+"))
            } else {
                format!("{prefix}{} ({})", matched.join("+"), missing.join(","))
            };
            (confidence, evidence, matched, missing)
        };

        let confidence_passes = |conf: DerivativeConfidence| -> bool {
            if conf < opts.min_confidence {
                return false;
            }
            if let Some(exact) = opts.exact_confidence {
                if conf != exact {
                    return false;
                }
            }
            true
        };
        let evidence_needle = opts
            .evidence_contains
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let evidence_passes = |ev_key: &str| -> bool {
            match &evidence_needle {
                Some(sub) => ev_key.to_ascii_lowercase().contains(sub.as_str()),
                None => true,
            }
        };

        let mut report = DerivativeLinkReport {
            dry_run: opts.dry_run,
            scanned_jpeg_assets: jpg_only.iter().filter(|j| in_storage_scope(j)).count() as u64,
            scanned_video_assets: 0,
            ..Default::default()
        };
        let mut handled_ids: HashSet<i64> = HashSet::new();

        // Phase 1: JPEG-only -> RAW-backed Original Asset
        for j in &jpg_only {
            if !in_storage_scope(j) {
                continue;
            }
            let Some(raw_cands) = raw_by_ts.get(&j.captured_at) else {
                continue;
            };
            let compat: Vec<&AssetBrief> = raw_cands
                .iter()
                .filter(|r| r.asset_id != j.asset_id && is_compatible(j, r))
                .collect();
            if compat.is_empty() {
                continue;
            }

            let stem_hits: Vec<&AssetBrief> = compat
                .iter()
                .copied()
                .filter(|r| {
                    j.files.iter().any(|jf| {
                        r.files
                            .iter()
                            .any(|rf| derivative_stem_matches(&jf.file_stem, &rf.file_stem))
                    })
                })
                .collect();

            let j_sub_norm = normalize_subsec(j.captured_subsec.as_deref());
            let subsec_hits: Vec<&AssetBrief> = if let Some(js) = j_sub_norm.as_deref() {
                compat
                    .iter()
                    .copied()
                    .filter(|r| normalize_subsec(r.captured_subsec.as_deref()).as_deref() == Some(js))
                    .collect()
            } else {
                Vec::new()
            };

            // Priority 0: Exact WPV_<ASSETID> prefix embedded by `find --copy-to --unique-names`
            let wpv_hit: Option<&AssetBrief> = j
                .files
                .iter()
                .find_map(|jf| wing_photovault_core::copy::parse_wpv_asset_id_from_name(&jf.file_stem))
                .and_then(|aid| {
                    if aid == j.asset_id {
                        None
                    } else {
                        compat.iter().copied().find(|r| r.asset_id == aid)
                    }
                });

            let chosen: Option<(&AssetBrief, &'static str)> = if let Some(target) = wpv_hit {
                Some((target, "wpv_asset_id"))
            } else if stem_hits.len() == 1 {
                Some((stem_hits[0], "timestamp+stem"))
            } else if subsec_hits.len() == 1 {
                Some((subsec_hits[0], "timestamp+subsec"))
            } else if compat.len() == 1 {
                Some((compat[0], "timestamp_unique"))
            } else {
                let exp_hits: Vec<&AssetBrief> = compat
                    .iter()
                    .copied()
                    .filter(|r| {
                        j.focal_length_mm.is_some()
                            && r.focal_length_mm == j.focal_length_mm
                            && j.f_number.is_some()
                            && r.f_number == j.f_number
                            && j.shutter_speed_str.is_some()
                            && r.shutter_speed_str == j.shutter_speed_str
                            && j.iso.is_some()
                            && r.iso == j.iso
                    })
                    .collect();
                if exp_hits.len() == 1 {
                    Some((exp_hits[0], "timestamp+exposure"))
                } else {
                    None
                }
            };

            match chosen {
                Some((target, reason)) => {
                    handled_ids.insert(j.asset_id);
                    let (confidence, evidence, matched_signals, missing_signals) =
                        evaluate_evidence(j, target, reason);
                    if !confidence_passes(confidence) {
                        report.filtered_by_confidence += 1;
                        continue;
                    }
                    let ev_key = format!("[{}] {}", confidence.short_label().trim(), evidence);
                    if !evidence_passes(&ev_key) {
                        report.filtered_by_evidence += 1;
                        continue;
                    }
                    report.linked_assets += 1;
                    report.linked_files += j.files.len() as u64;
                    *report
                        .by_confidence
                        .entry(confidence.as_str().to_string())
                        .or_insert(0) += 1;
                    *report.by_evidence.entry(ev_key).or_insert(0) += 1;
                    *report.by_reason.entry(reason.to_string()).or_insert(0) += 1;
                    report.matches.push(DerivativeMatchRow {
                        derivative_asset_id: j.asset_id,
                        target_asset_id: target.asset_id,
                        derivative_file_ids: j.files.iter().map(|f| f.file_id).collect(),
                        derivative_path: primary_path(j),
                        target_path: primary_path(target),
                        captured_at: j.captured_at.clone(),
                        match_reason: reason.to_string(),
                        confidence,
                        evidence,
                        matched_signals,
                        missing_signals,
                    });
                }
                None => {
                    report.ambiguous_skipped += 1;
                    if report.ambiguous_samples.len() < 20 {
                        report.ambiguous_samples.push(DerivativeAmbiguousRow {
                            derivative_asset_id: j.asset_id,
                            derivative_path: primary_path(j),
                            captured_at: j.captured_at.clone(),
                            candidate_paths: compat.iter().take(4).map(|c| primary_path(c)).collect(),
                        });
                    }
                }
            }
        }

        // Phase 2: Remaining JPEG-only -> JPEG-only (same captured_at + compatible + stem-related)
        if opts.include_jpeg_to_jpeg {
            let mut rem_by_ts: HashMap<String, Vec<&AssetBrief>> = HashMap::new();
            for j in &jpg_only {
                if !handled_ids.contains(&j.asset_id) && !j.has_raw {
                    rem_by_ts.entry(j.captured_at.clone()).or_default().push(j);
                }
            }
            let mut ts_keys: Vec<String> = rem_by_ts.keys().cloned().collect();
            ts_keys.sort();

            for ts in ts_keys {
                let grp = &rem_by_ts[&ts];
                if grp.len() < 2 {
                    continue;
                }
                let mut ordered = grp.clone();
                ordered.sort_by(|a, b| {
                    let a_deriv = is_derivative_like_path(&primary_path(a));
                    let b_deriv = is_derivative_like_path(&primary_path(b));
                    let a_max_sz = a.files.iter().map(|f| f.byte_size).max().unwrap_or(0);
                    let b_max_sz = b.files.iter().map(|f| f.byte_size).max().unwrap_or(0);
                    b.has_curation
                        .cmp(&a.has_curation)
                        .then_with(|| a_deriv.cmp(&b_deriv))
                        .then_with(|| b.pixel_area.cmp(&a.pixel_area))
                        .then_with(|| b_max_sz.cmp(&a_max_sz))
                        .then_with(|| a.asset_id.cmp(&b.asset_id))
                });

                // Each remaining asset looks for an unambiguous higher-ranked stem-related anchor
                let mut absorbed: HashSet<i64> = HashSet::new();
                for idx in 1..ordered.len() {
                    let cand = ordered[idx];
                    if !in_storage_scope(cand) {
                        continue;
                    }
                    let anchors: Vec<&AssetBrief> = ordered[..idx]
                        .iter()
                        .copied()
                        .filter(|anc| !absorbed.contains(&anc.asset_id))
                        .filter(|anc| is_compatible(cand, anc))
                        .filter(|anc| {
                            cand.files.iter().any(|cf| {
                                anc.files.iter().any(|af| {
                                    derivative_stem_matches(&cf.file_stem, &af.file_stem)
                                        || derivative_stem_matches(&af.file_stem, &cf.file_stem)
                                })
                            })
                        })
                        .collect();
                    if anchors.len() == 1 {
                        let target = anchors[0];
                        let reason = "jpeg_to_jpeg:timestamp+stem";
                        let (confidence, evidence, matched_signals, missing_signals) =
                            evaluate_evidence(cand, target, reason);
                        if !confidence_passes(confidence) {
                            report.filtered_by_confidence += 1;
                            continue;
                        }
                        let ev_key = format!("[{}] {}", confidence.short_label().trim(), evidence);
                        if !evidence_passes(&ev_key) {
                            report.filtered_by_evidence += 1;
                            continue;
                        }
                        absorbed.insert(cand.asset_id);
                        report.linked_assets += 1;
                        report.linked_files += cand.files.len() as u64;
                        *report
                            .by_confidence
                            .entry(confidence.as_str().to_string())
                            .or_insert(0) += 1;
                        *report.by_evidence.entry(ev_key).or_insert(0) += 1;
                        *report.by_reason.entry(reason.to_string()).or_insert(0) += 1;
                        report.matches.push(DerivativeMatchRow {
                            derivative_asset_id: cand.asset_id,
                            target_asset_id: target.asset_id,
                            derivative_file_ids: cand.files.iter().map(|f| f.file_id).collect(),
                            derivative_path: primary_path(cand),
                            target_path: primary_path(target),
                            captured_at: cand.captured_at.clone(),
                            match_reason: reason.to_string(),
                            confidence,
                            evidence,
                            matched_signals,
                            missing_signals,
                        });
                    }
                }
            }
        }

        // Phase 3: Video-only -> Video-only derivatives (e.g. transcoded `.mp4` -> original `.MOV`/`.AVI`)
        if opts.include_video_to_video && video_only.len() >= 2 {
            video_only.sort_by_key(|a| a.asset_id);

            let in_video_path_scope = |v: &AssetBrief| -> bool {
                v.files.iter().any(|f| {
                    let storage_ok = match &opts.storage_id {
                        Some(sid) => f.storage_id == *sid,
                        None => true,
                    };
                    storage_ok
                        && matches_rel_path_filter_with_regex(
                            &f.rel_path,
                            opts.path_prefix.as_deref(),
                            opts.path_contains.as_deref(),
                            compiled_path_regex.as_ref(),
                        )
                })
            };

            let in_video_date_scope = |cand: &AssetBrief, target: Option<&AssetBrief>| -> bool {
                if date_from.is_none() && date_to.is_none() {
                    return true;
                }
                let eff_ts = if is_valid_captured_at(&cand.captured_at) {
                    Some(cand.captured_at.as_str())
                } else {
                    target
                        .map(|t| t.captured_at.as_str())
                        .filter(|s| is_valid_captured_at(s))
                };
                let Some(ts) = eff_ts else {
                    return false;
                };
                if let Some(ref f) = date_from {
                    if ts < f.as_str() {
                        return false;
                    }
                }
                if let Some(ref t) = date_to {
                    if ts > t.as_str() {
                        return false;
                    }
                }
                true
            };

            report.scanned_video_assets = video_only
                .iter()
                .filter(|v| in_video_path_scope(v))
                .count() as u64;

            let video_container_rank = |a: &AssetBrief| -> u8 {
                if a.files
                    .iter()
                    .any(|f| matches!(f.format.as_str(), "mov" | "avi"))
                {
                    0
                } else if a.files.iter().any(|f| f.format == "mp4") {
                    1
                } else {
                    2
                }
            };

            let video_anchor_cmp = |a: &AssetBrief, b: &AssetBrief| -> std::cmp::Ordering {
                let a_deriv = is_derivative_like_path(&primary_path(a));
                let b_deriv = is_derivative_like_path(&primary_path(b));
                let a_max_sz = a.files.iter().map(|f| f.byte_size).max().unwrap_or(0);
                let b_max_sz = b.files.iter().map(|f| f.byte_size).max().unwrap_or(0);
                b.has_curation
                    .cmp(&a.has_curation)
                    .then_with(|| a_deriv.cmp(&b_deriv))
                    .then_with(|| video_container_rank(a).cmp(&video_container_rank(b)))
                    .then_with(|| b.pixel_area.cmp(&a.pixel_area))
                    .then_with(|| b_max_sz.cmp(&a_max_sz))
                    .then_with(|| a.asset_id.cmp(&b.asset_id))
            };

            let opt_duration_compatible_if_both = |a: Option<i64>, b: Option<i64>| -> bool {
                match (a, b) {
                    (Some(da), Some(db)) if da > 0 && db > 0 => {
                        let tol = ((da.max(db) as u64) / 20).max(2_000);
                        da.abs_diff(db) <= tol
                    }
                    _ => true,
                }
            };

            let is_video_compatible = |cand: &AssetBrief, anc: &AssetBrief| -> bool {
                opt_eq_ci_if_both(&cand.camera_model, &anc.camera_model)
                    && opt_serial_eq_if_both(&cand.camera_serial, &anc.camera_serial)
                    && opt_duration_compatible_if_both(cand.duration_ms, anc.duration_ms)
                    && !has_conflicting_camera_frame_stems(
                        cand.files.iter().map(|f| f.file_stem.as_str()),
                        anc.files.iter().map(|f| f.file_stem.as_str()),
                    )
            };

            let shares_dir = |a: &AssetBrief, b: &AssetBrief| -> bool {
                a.files.iter().any(|af| {
                    let ad = dir_key(&af.rel_path);
                    b.files.iter().any(|bf| dir_key(&bf.rel_path) == ad)
                })
            };

            let video_stems_related = |cand: &AssetBrief, anc: &AssetBrief| -> bool {
                cand.files.iter().any(|cf| {
                    anc.files.iter().any(|af| {
                        derivative_stem_matches(&cf.file_stem, &af.file_stem)
                            || derivative_stem_matches(&af.file_stem, &cf.file_stem)
                    })
                })
            };

            let evaluate_video_evidence =
                |cand: &AssetBrief,
                 target: &AssetBrief,
                 reason: &str|
                 -> (DerivativeConfidence, String, Vec<String>, Vec<String>) {
                    let is_wpv = reason == "video_to_video:wpv_asset_id";
                    let ts_matched = is_valid_captured_at(&cand.captured_at)
                        && is_valid_captured_at(&target.captured_at)
                        && cand.captured_at == target.captured_at;
                    let same_dir = shares_dir(cand, target);
                    let serial_matched =
                        cand.camera_serial.is_some() && target.camera_serial.is_some();
                    let model_matched =
                        cand.camera_model.is_some() && target.camera_model.is_some();
                    let duration_matched = matches!(
                        (cand.duration_ms, target.duration_ms),
                        (Some(a), Some(b)) if a > 0 && b > 0
                    );
                    let stem_matched = video_stems_related(cand, target);
                    let fmt_upgrade = video_container_rank(target) < video_container_rank(cand);

                    let mut matched = Vec::new();
                    if is_wpv {
                        matched.push("wpv_id".to_string());
                    }
                    if ts_matched {
                        matched.push("ts".to_string());
                    }
                    if same_dir {
                        matched.push("same_dir".to_string());
                    }
                    if serial_matched {
                        matched.push("serial".to_string());
                    }
                    if model_matched {
                        matched.push("model".to_string());
                    }
                    if duration_matched {
                        matched.push("duration".to_string());
                    }
                    if stem_matched {
                        matched.push("stem".to_string());
                    }
                    if fmt_upgrade {
                        matched.push("fmt".to_string());
                    }

                    let mut missing = Vec::new();
                    if !ts_matched {
                        missing.push("no-ts".to_string());
                    }
                    if !duration_matched {
                        missing.push("no-duration".to_string());
                    }
                    if !model_matched {
                        missing.push("no-model".to_string());
                    }

                    let confidence = if is_wpv
                        || serial_matched
                        || (ts_matched
                            && stem_matched
                            && (model_matched || duration_matched || same_dir))
                    {
                        DerivativeConfidence::High
                    } else if (same_dir
                        && stem_matched
                        && (duration_matched || model_matched || fmt_upgrade))
                        || (ts_matched && stem_matched)
                    {
                        DerivativeConfidence::Medium
                    } else {
                        DerivativeConfidence::Low
                    };

                    let evidence = if missing.is_empty() {
                        format!("v2v:{}", matched.join("+"))
                    } else {
                        format!("v2v:{} ({})", matched.join("+"), missing.join(","))
                    };
                    (confidence, evidence, matched, missing)
                };

            let mut video_absorbed: HashSet<i64> = HashSet::new();
            let mut record_video_match = |cand: &AssetBrief,
                                          target: &AssetBrief,
                                          reason: &str,
                                          absorbed_set: &mut HashSet<i64>| {
                let (confidence, evidence, matched_signals, missing_signals) =
                    evaluate_video_evidence(cand, target, reason);
                if !confidence_passes(confidence) {
                    report.filtered_by_confidence += 1;
                    return;
                }
                let ev_key = format!("[{}] {}", confidence.short_label().trim(), evidence);
                if !evidence_passes(&ev_key) {
                    report.filtered_by_evidence += 1;
                    return;
                }
                absorbed_set.insert(cand.asset_id);
                report.linked_assets += 1;
                report.linked_files += cand.files.len() as u64;
                *report
                    .by_confidence
                    .entry(confidence.as_str().to_string())
                    .or_insert(0) += 1;
                *report.by_evidence.entry(ev_key).or_insert(0) += 1;
                *report.by_reason.entry(reason.to_string()).or_insert(0) += 1;
                let display_ts = if is_valid_captured_at(&cand.captured_at) {
                    cand.captured_at.clone()
                } else {
                    target.captured_at.clone()
                };
                report.matches.push(DerivativeMatchRow {
                    derivative_asset_id: cand.asset_id,
                    target_asset_id: target.asset_id,
                    derivative_file_ids: cand.files.iter().map(|f| f.file_id).collect(),
                    derivative_path: primary_path(cand),
                    target_path: primary_path(target),
                    captured_at: display_ts,
                    match_reason: reason.to_string(),
                    confidence,
                    evidence,
                    matched_signals,
                    missing_signals,
                });
            };

            // Priority 0: Exact WPV_<ASSETID> prefix embedded by `find --copy-to --unique-names`
            let video_by_id: HashMap<i64, &AssetBrief> =
                video_only.iter().map(|v| (v.asset_id, v)).collect();
            for cand in &video_only {
                if video_absorbed.contains(&cand.asset_id) || !in_video_path_scope(cand) {
                    continue;
                }
                let wpv_target = cand
                    .files
                    .iter()
                    .find_map(|vf| {
                        wing_photovault_core::copy::parse_wpv_asset_id_from_name(&vf.file_stem)
                    })
                    .and_then(|aid| {
                        if aid == cand.asset_id || video_absorbed.contains(&aid) {
                            None
                        } else {
                            video_by_id.get(&aid).copied()
                        }
                    })
                    .filter(|anc| is_video_compatible(cand, anc));
                if let Some(target) = wpv_target {
                    if in_video_date_scope(cand, Some(target)) {
                        record_video_match(
                            cand,
                            target,
                            "video_to_video:wpv_asset_id",
                            &mut video_absorbed,
                        );
                    }
                }
            }

            // Priority 1: Exact captured_at + stem match (cross-directory & cross-storage)
            let mut vid_by_ts: HashMap<String, Vec<&AssetBrief>> = HashMap::new();
            for v in &video_only {
                if !video_absorbed.contains(&v.asset_id) && is_valid_captured_at(&v.captured_at) {
                    vid_by_ts.entry(v.captured_at.clone()).or_default().push(v);
                }
            }
            let mut vid_ts_keys: Vec<String> = vid_by_ts.keys().cloned().collect();
            vid_ts_keys.sort();

            for ts in vid_ts_keys {
                let grp = &vid_by_ts[&ts];
                if grp.len() < 2 {
                    continue;
                }
                let mut ordered = grp.clone();
                ordered.sort_by(|a, b| video_anchor_cmp(a, b));

                for idx in 1..ordered.len() {
                    let cand = ordered[idx];
                    if video_absorbed.contains(&cand.asset_id) || !in_video_path_scope(cand) {
                        continue;
                    }
                    let anchors: Vec<&AssetBrief> = ordered[..idx]
                        .iter()
                        .copied()
                        .filter(|anc| !video_absorbed.contains(&anc.asset_id))
                        .filter(|anc| is_video_compatible(cand, anc))
                        .filter(|anc| video_stems_related(cand, anc))
                        .collect();
                    if anchors.len() == 1 {
                        let target = anchors[0];
                        if in_video_date_scope(cand, Some(target)) {
                            record_video_match(
                                cand,
                                target,
                                "video_to_video:timestamp+stem",
                                &mut video_absorbed,
                            );
                        }
                    } else if anchors.len() > 1 && in_video_date_scope(cand, None) {
                        report.ambiguous_skipped += 1;
                        if report.ambiguous_samples.len() < 20 {
                            report.ambiguous_samples.push(DerivativeAmbiguousRow {
                                derivative_asset_id: cand.asset_id,
                                derivative_path: primary_path(cand),
                                captured_at: cand.captured_at.clone(),
                                candidate_paths: anchors
                                    .iter()
                                    .take(4)
                                    .map(|c| primary_path(c))
                                    .collect(),
                            });
                        }
                    }
                }
            }

            // Priority 2: Same directory + stem match (handles transcoded `.mp4` with stripped/shifted `captured_at`)
            let mut vid_by_dir: HashMap<String, Vec<&AssetBrief>> = HashMap::new();
            for v in &video_only {
                if video_absorbed.contains(&v.asset_id) {
                    continue;
                }
                let mut seen_dirs: HashSet<String> = HashSet::new();
                for f in &v.files {
                    let dk = dir_key(&f.rel_path);
                    if seen_dirs.insert(dk.clone()) {
                        vid_by_dir.entry(dk).or_default().push(v);
                    }
                }
            }
            let mut vid_dir_keys: Vec<String> = vid_by_dir.keys().cloned().collect();
            vid_dir_keys.sort();

            for dk in vid_dir_keys {
                let grp = &vid_by_dir[&dk];
                if grp.len() < 2 {
                    continue;
                }
                let mut ordered = grp.clone();
                ordered.sort_by(|a, b| video_anchor_cmp(a, b));

                for idx in 1..ordered.len() {
                    let cand = ordered[idx];
                    if video_absorbed.contains(&cand.asset_id) || !in_video_path_scope(cand) {
                        continue;
                    }
                    let anchors: Vec<&AssetBrief> = ordered[..idx]
                        .iter()
                        .copied()
                        .filter(|anc| !video_absorbed.contains(&anc.asset_id))
                        .filter(|anc| is_video_compatible(cand, anc))
                        .filter(|anc| video_stems_related(cand, anc))
                        .filter(|anc| {
                            let fmt_upgrade =
                                video_container_rank(anc) < video_container_rank(cand);
                            let deriv_path = is_derivative_like_path(&primary_path(cand));
                            let suffixed_stem = cand.files.iter().any(|cf| {
                                anc.files.iter().any(|af| {
                                    !cf.file_stem.eq_ignore_ascii_case(&af.file_stem)
                                        && derivative_stem_matches(&cf.file_stem, &af.file_stem)
                                })
                            });
                            fmt_upgrade || deriv_path || suffixed_stem
                        })
                        .collect();
                    if anchors.len() == 1 {
                        let target = anchors[0];
                        if in_video_date_scope(cand, Some(target)) {
                            record_video_match(
                                cand,
                                target,
                                "video_to_video:same_dir+stem",
                                &mut video_absorbed,
                            );
                        }
                    } else if anchors.len() > 1 && in_video_date_scope(cand, anchors.first().copied()) {
                        report.ambiguous_skipped += 1;
                        if report.ambiguous_samples.len() < 20 {
                            report.ambiguous_samples.push(DerivativeAmbiguousRow {
                                derivative_asset_id: cand.asset_id,
                                derivative_path: primary_path(cand),
                                captured_at: if is_valid_captured_at(&cand.captured_at) {
                                    cand.captured_at.clone()
                                } else {
                                    anchors[0].captured_at.clone()
                                },
                                candidate_paths: anchors
                                    .iter()
                                    .take(4)
                                    .map(|c| primary_path(c))
                                    .collect(),
                            });
                        }
                    }
                }
            }
        }

        Ok(report)
    }

    /// Preview unlinking a linked derivative (`role = 'exported'`) into a new independent logical Asset.
    ///
    /// Fail Closed: when multiple copies of the same `content_id` belong to the current Asset and
    /// `all_copies` is `false`, refuses single-file unlinking and lists all affected copies so a
    /// single content is never split across multiple Assets.
    pub fn plan_unlink_derivative(
        &self,
        file_id: i64,
        all_copies: bool,
    ) -> DbResult<UnlinkDerivativePlan> {
        resolve_unlink_derivative_plan(&self.conn, file_id, all_copies)
    }

    /// Unlink a previously linked derivative (`role = 'exported'`) back into its own independent
    /// logical Asset without touching disk.
    ///
    /// When multiple copies share the same `content_id` on the current Asset, pass `all_copies = true`
    /// to move all copies of that content atomically in one transaction (leaving other contents such as
    /// original `.MOV` / `.THM` untouched on the old Asset). When `all_copies = false`, multi-copy
    /// unlinking is refused (Fail Closed) with a list of all affected copies.
    pub fn unlink_derivative_file_with_scope(
        &mut self,
        file_id: i64,
        all_copies: bool,
    ) -> DbResult<UnlinkDerivativeResult> {
        struct SeedMetaRow {
            captured_at: Option<String>,
            captured_subsec: Option<String>,
            camera_make: Option<String>,
            camera_model: Option<String>,
            camera_serial: Option<String>,
            lens_model_raw: Option<String>,
            lens_model: Option<String>,
            focal_length_mm: Option<f64>,
            focal_length_35mm: Option<f64>,
            f_number: Option<f64>,
            shutter_speed_str: Option<String>,
            iso: Option<i64>,
            width: Option<i64>,
            height: Option<i64>,
            duration_ms: Option<i64>,
            fps: Option<f64>,
        }

        let tx = self.conn.transaction()?;
        let plan = resolve_unlink_derivative_plan(&tx, file_id, all_copies)?;

        let now = Utc::now().to_rfc3339();
        let new_public_id = Uuid::now_v7().to_string();

        // Seed the new independent asset from content_metadata when available
        let meta_row = if let Some(cid) = plan.content_id {
            tx.query_row(
                "SELECT captured_at, captured_subsec, camera_make, camera_model, camera_serial,
                        lens_model_raw, lens_model, focal_length_mm, focal_length_35mm, f_number,
                        shutter_speed_str, iso, width, height, duration_ms, fps
                 FROM content_metadata
                 WHERE content_id = ?1
                 LIMIT 1",
                params![cid],
                |r| {
                    Ok(SeedMetaRow {
                        captured_at: r.get(0)?,
                        captured_subsec: r.get(1)?,
                        camera_make: r.get(2)?,
                        camera_model: r.get(3)?,
                        camera_serial: r.get(4)?,
                        lens_model_raw: r.get(5)?,
                        lens_model: r.get(6)?,
                        focal_length_mm: r.get(7)?,
                        focal_length_35mm: r.get(8)?,
                        f_number: r.get(9)?,
                        shutter_speed_str: r.get(10)?,
                        iso: r.get(11)?,
                        width: r.get(12)?,
                        height: r.get(13)?,
                        duration_ms: r.get(14)?,
                        fps: r.get(15)?,
                    })
                },
            )
            .optional()?
        } else {
            None
        };

        if let Some(m) = meta_row {
            tx.execute(
                "INSERT INTO assets (
                    public_id, captured_at, captured_subsec, camera_make, camera_model, camera_serial,
                    lens_model_raw, lens_model, focal_length_mm, focal_length_35mm, f_number,
                    shutter_speed_str, iso, width, height, duration_ms, fps, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?18)",
                params![
                    new_public_id,
                    m.captured_at,
                    m.captured_subsec,
                    m.camera_make,
                    m.camera_model,
                    m.camera_serial,
                    m.lens_model_raw,
                    m.lens_model,
                    m.focal_length_mm,
                    m.focal_length_35mm,
                    m.f_number,
                    m.shutter_speed_str,
                    m.iso,
                    m.width,
                    m.height,
                    m.duration_ms,
                    m.fps,
                    now
                ],
            )?;
        } else {
            tx.execute(
                "INSERT INTO assets (public_id, created_at, updated_at) VALUES (?1, ?2, ?2)",
                params![new_public_id, now],
            )?;
        }
        let new_asset_id = tx.last_insert_rowid();

        {
            let mut upd = tx.prepare_cached(
                "UPDATE files
                 SET asset_id = ?1,
                     role = CASE
                         WHEN role = 'exported' AND (SELECT tier FROM storages WHERE id = files.storage_id) = 'backup' THEN 'backup'
                         WHEN role = 'exported' THEN 'original'
                         ELSE role
                     END,
                     updated_at = ?2
                 WHERE id = ?3",
            )?;
            for af in &plan.affected_files {
                upd.execute(params![new_asset_id, now, af.file_id])?;
            }
        }
        if let Some(cid) = plan.content_id {
            // Keep any trashed/quarantined copies of the same content aligned with the new Asset
            // and restore their active `orig_role` from `exported` back to `original`/`backup`.
            tx.execute(
                "UPDATE trash_records
                 SET asset_id = ?1,
                     orig_role = CASE
                         WHEN status = 'trashed' AND orig_role = 'exported'
                              AND (SELECT tier FROM storages WHERE id = trash_records.orig_storage_id) = 'backup' THEN 'backup'
                         WHEN status = 'trashed' AND orig_role = 'exported' THEN 'original'
                         ELSE orig_role
                     END
                 WHERE content_id = ?2 AND asset_id = ?3",
                params![new_asset_id, cid, plan.old_asset_id],
            )?;
            tx.execute(
                "UPDATE quarantine_records
                 SET asset_id = ?1,
                     orig_role = CASE
                         WHEN status = 'quarantined' AND orig_role = 'exported'
                              AND (SELECT tier FROM storages WHERE id = quarantine_records.orig_storage_id) = 'backup' THEN 'backup'
                         WHEN status = 'quarantined' AND orig_role = 'exported' THEN 'original'
                         ELSE orig_role
                     END
                 WHERE content_id = ?2 AND asset_id = ?3",
                params![new_asset_id, cid, plan.old_asset_id],
            )?;
        }
        bump_catalog_generation_conn(&tx)?;
        tx.commit()?;
        Ok(UnlinkDerivativeResult {
            file_id: plan.file_id,
            storage_id: plan.storage_id,
            rel_path: plan.rel_path,
            old_asset_id: plan.old_asset_id,
            new_asset_id,
            affected_files: plan.affected_files,
        })
    }

    /// Unlink a single-copy linked derivative (`role = 'exported'`) back into its own independent
    /// logical Asset (`role = 'original'`) without touching disk.
    /// Refuses (Fail Closed) if multiple copies of the same content exist on the Asset.
    pub fn unlink_derivative_file(&mut self, file_id: i64) -> DbResult<(i64, i64, String, String)> {
        let res = self.unlink_derivative_file_with_scope(file_id, false)?;
        Ok((res.old_asset_id, res.new_asset_id, res.storage_id, res.rel_path))
    }

    /// Link retouched/exported JPEG derivatives to their parent original Assets in the DB.
    /// When `opts.dry_run` is `true`, no database writes are performed.
    /// Never modifies any file on disk; only updates logical `asset_id` and `files.role = 'exported'` in SQLite.
    pub fn link_derivative_jpegs(
        &mut self,
        opts: &DerivativeLinkOptions,
    ) -> DbResult<DerivativeLinkReport> {
        let report = self.plan_derivative_jpegs(opts)?;
        if opts.dry_run || report.matches.is_empty() {
            return Ok(report);
        }

        let now = Utc::now().to_rfc3339();
        let mut affected_storages: HashSet<String> = HashSet::new();
        let tx = self.conn.transaction()?;
        for m in &report.matches {
            {
                let mut st_stmt = tx.prepare_cached(
                    "SELECT DISTINCT storage_id FROM files WHERE asset_id IN (?1, ?2)",
                )?;
                let st_rows =
                    st_stmt.query_map(params![m.target_asset_id, m.derivative_asset_id], |r| {
                        r.get::<_, String>(0)
                    })?;
                for sr in st_rows {
                    affected_storages.insert(sr?);
                }
            }
            // Preserve original Asset metadata; only backfill NULL columns from the absorbed asset
            tx.execute(
                "UPDATE assets SET
                    captured_at = COALESCE(captured_at, (SELECT captured_at FROM assets WHERE id = ?2)),
                    captured_subsec = COALESCE(captured_subsec, (SELECT captured_subsec FROM assets WHERE id = ?2)),
                    camera_make = COALESCE(camera_make, (SELECT camera_make FROM assets WHERE id = ?2)),
                    camera_model = COALESCE(camera_model, (SELECT camera_model FROM assets WHERE id = ?2)),
                    camera_serial = COALESCE(camera_serial, (SELECT camera_serial FROM assets WHERE id = ?2)),
                    lens_model_raw = COALESCE(lens_model_raw, (SELECT lens_model_raw FROM assets WHERE id = ?2)),
                    lens_model = COALESCE(lens_model, (SELECT lens_model FROM assets WHERE id = ?2)),
                    focal_length_mm = COALESCE(focal_length_mm, (SELECT focal_length_mm FROM assets WHERE id = ?2)),
                    focal_length_35mm = COALESCE(focal_length_35mm, (SELECT focal_length_35mm FROM assets WHERE id = ?2)),
                    f_number = COALESCE(f_number, (SELECT f_number FROM assets WHERE id = ?2)),
                    shutter_speed_s = COALESCE(shutter_speed_s, (SELECT shutter_speed_s FROM assets WHERE id = ?2)),
                    shutter_speed_str = COALESCE(shutter_speed_str, (SELECT shutter_speed_str FROM assets WHERE id = ?2)),
                    iso = COALESCE(iso, (SELECT iso FROM assets WHERE id = ?2)),
                    exposure_bias = COALESCE(exposure_bias, (SELECT exposure_bias FROM assets WHERE id = ?2)),
                    width = COALESCE(width, (SELECT width FROM assets WHERE id = ?2)),
                    height = COALESCE(height, (SELECT height FROM assets WHERE id = ?2)),
                    orientation = COALESCE(orientation, (SELECT orientation FROM assets WHERE id = ?2)),
                    gps_lat = COALESCE(gps_lat, (SELECT gps_lat FROM assets WHERE id = ?2)),
                    gps_lon = COALESCE(gps_lon, (SELECT gps_lon FROM assets WHERE id = ?2)),
                    duration_ms = COALESCE(duration_ms, (SELECT duration_ms FROM assets WHERE id = ?2)),
                    fps = COALESCE(fps, (SELECT fps FROM assets WHERE id = ?2)),
                    updated_at = ?3
                 WHERE id = ?1",
                params![m.target_asset_id, m.derivative_asset_id, now],
            )?;

            // Re-point derivative files to target asset and mark active media rows `role = 'exported'`
            // while preserving sidecar and hidden/lifecycle roles (`trashed`, `quarantined`, `deleted`)
            // so pending trash/quarantine restores match `expected_hidden_role` cleanly.
            tx.execute(
                "UPDATE files
                 SET asset_id = ?1,
                     role = CASE
                         WHEN role IN ('sidecar', 'trashed', 'quarantined', 'deleted') THEN role
                         ELSE 'exported'
                     END,
                     updated_at = ?3
                 WHERE asset_id = ?2",
                params![m.target_asset_id, m.derivative_asset_id, now],
            )?;

            // Re-point audit journal, quarantine & trash records from absorbed derivative asset -> target asset.
            // Update active trash/quarantine `orig_role` to `'exported'` (except sidecars) so restoring them
            // matches their sibling linked derivative copies.
            tx.execute(
                "UPDATE operation_journal SET asset_id = ?1 WHERE asset_id = ?2",
                params![m.target_asset_id, m.derivative_asset_id],
            )?;
            tx.execute(
                "UPDATE quarantine_records
                 SET asset_id = ?1,
                     orig_role = CASE
                         WHEN status = 'quarantined' AND orig_role != 'sidecar' THEN 'exported'
                         ELSE orig_role
                     END
                 WHERE asset_id = ?2",
                params![m.target_asset_id, m.derivative_asset_id],
            )?;
            tx.execute(
                "UPDATE trash_records
                 SET asset_id = ?1,
                     orig_role = CASE
                         WHEN status = 'trashed' AND orig_role != 'sidecar' THEN 'exported'
                         ELSE orig_role
                     END
                 WHERE asset_id = ?2",
                params![m.target_asset_id, m.derivative_asset_id],
            )?;

            // Fail Closed: abort the merge transaction if any active trashed record still points at the absorbed asset
            let remaining_trashed: i64 = tx.query_row(
                "SELECT COUNT(*) FROM trash_records WHERE asset_id = ?1 AND status = 'trashed'",
                params![m.derivative_asset_id],
                |r| r.get(0),
            )?;
            if remaining_trashed > 0 {
                return Err(DbError::InvalidInput(format!(
                    "cannot merge derivative asset #{}: {} active trash record(s) still reference it",
                    m.derivative_asset_id, remaining_trashed
                )));
            }

            // Clean up now-unreferenced absorbed asset row safely
            tx.execute(
                "DELETE FROM assets
                 WHERE id = ?1
                   AND NOT EXISTS (SELECT 1 FROM files WHERE asset_id = ?1)
                   AND NOT EXISTS (SELECT 1 FROM operation_journal WHERE asset_id = ?1)
                   AND NOT EXISTS (SELECT 1 FROM quarantine_records WHERE asset_id = ?1)
                   AND NOT EXISTS (SELECT 1 FROM trash_records WHERE asset_id = ?1)",
                params![m.derivative_asset_id],
            )?;
        }
        if !report.matches.is_empty() {
            bump_catalog_generation_conn(&tx)?;
        }
        tx.commit()?;

        // Merging derivative assets can disambiguate previously-unlinked sidecars (`.thm`, `.xmp`)
        let mut sorted_storages: Vec<String> = affected_storages.into_iter().collect();
        sorted_storages.sort();
        for sid in sorted_storages {
            let _ = self.link_sidecar_files(&sid)?;
        }

        Ok(report)
    }

    // -------------------------------------------------------------------------
    // Phase 2: Operation Journal & Integrity Verification
    // -------------------------------------------------------------------------

    pub fn insert_journal_entry(&self, input: &JournalEntryInput) -> DbResult<i64> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "INSERT INTO operation_journal (
                op_group_id, op_type, state, host_id, asset_id, file_id,
                src_storage_id, src_rel_path, dst_storage_id, dst_rel_path,
                expected_algo, expected_hash, actual_hash, byte_size, error_message,
                created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?16)",
            params![
                input.op_group_id,
                input.op_type,
                input.state,
                input.host_id,
                input.asset_id,
                input.file_id,
                input.src_storage_id,
                input.src_rel_path,
                input.dst_storage_id,
                input.dst_rel_path,
                input.expected_algo,
                input.expected_hash,
                input.actual_hash,
                input.byte_size,
                input.error_message,
                now,
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn insert_journal_entries_batch(&mut self, inputs: &[JournalEntryInput]) -> DbResult<()> {
        if inputs.is_empty() {
            return Ok(());
        }
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO operation_journal (
                    op_group_id, op_type, state, host_id, asset_id, file_id,
                    src_storage_id, src_rel_path, dst_storage_id, dst_rel_path,
                    expected_algo, expected_hash, actual_hash, byte_size, error_message,
                    created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?16)",
            )?;
            let mut resolve_stmt = tx.prepare_cached(
                "UPDATE operation_journal
                 SET state = 'resolved',
                     error_message = CASE
                         WHEN error_message IS NULL OR error_message = '' THEN 'resolved by subsequent committed copy'
                         ELSE error_message || ' | resolved by subsequent committed copy'
                     END,
                     updated_at = ?1
                 WHERE state = 'failed'
                   AND dst_storage_id = ?2
                   AND dst_rel_path = ?3",
            )?;
            for input in inputs {
                stmt.execute(params![
                    input.op_group_id,
                    input.op_type,
                    input.state,
                    input.host_id,
                    input.asset_id,
                    input.file_id,
                    input.src_storage_id,
                    input.src_rel_path,
                    input.dst_storage_id,
                    input.dst_rel_path,
                    input.expected_algo,
                    input.expected_hash,
                    input.actual_hash,
                    input.byte_size,
                    input.error_message,
                    now,
                ])?;
                if input.state.eq_ignore_ascii_case("committed") {
                    if let (Some(dst_st), Some(dst_rel)) =
                        (input.dst_storage_id.as_deref(), input.dst_rel_path.as_deref())
                    {
                        resolve_stmt.execute(params![now, dst_st, dst_rel])?;
                    }
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn update_journal_state(
        &self,
        id: i64,
        state: &str,
        actual_hash: Option<&str>,
        error_message: Option<&str>,
    ) -> DbResult<()> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "UPDATE operation_journal
             SET state = ?1,
                 actual_hash = COALESCE(?2, actual_hash),
                 error_message = COALESCE(?3, error_message),
                 updated_at = ?4
             WHERE id = ?5",
            params![state, actual_hash, error_message, now, id],
        )?;
        Ok(())
    }

    pub fn list_journal_entries(&self, filter: &JournalFilter) -> DbResult<Vec<JournalRow>> {
        let mut sql = String::from(
            "SELECT id, op_group_id, op_type, state, host_id, asset_id, file_id,
                    src_storage_id, src_rel_path, dst_storage_id, dst_rel_path,
                    expected_algo, expected_hash, actual_hash, byte_size, error_message,
                    created_at, updated_at
             FROM operation_journal
             WHERE 1=1",
        );
        let mut binds: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(op) = &filter.op_type {
            sql.push_str(" AND LOWER(op_type) = LOWER(?)");
            binds.push(op.clone().into());
        }
        if let Some(st) = &filter.state {
            sql.push_str(" AND LOWER(state) = LOWER(?)");
            binds.push(st.clone().into());
        }
        if filter.incomplete_only {
            sql.push_str(
                " AND state NOT IN ('committed', 'failed', 'rolled_back', 'resolved', 'ignored')",
            );
        }
        sql.push_str(" ORDER BY id DESC");
        if let Some(limit) = filter.limit {
            if limit > 0 {
                sql.push_str(" LIMIT ?");
                binds.push((limit as i64).into());
            }
        }

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(binds), |r| {
            Ok(JournalRow {
                id: r.get(0)?,
                op_group_id: r.get(1)?,
                op_type: r.get(2)?,
                state: r.get(3)?,
                host_id: r.get(4)?,
                asset_id: r.get(5)?,
                file_id: r.get(6)?,
                src_storage_id: r.get(7)?,
                src_rel_path: r.get(8)?,
                dst_storage_id: r.get(9)?,
                dst_rel_path: r.get(10)?,
                expected_algo: r.get(11)?,
                expected_hash: r.get(12)?,
                actual_hash: r.get(13)?,
                byte_size: r.get(14)?,
                error_message: r.get(15)?,
                created_at: r.get(16)?,
                updated_at: r.get(17)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }


    /// Check whether a `present` catalog entry already exists at `(storage_id, rel_path)`
    /// (and, when `expected_hash` is provided, matches that content hash).
    /// Used by `wingpv recover` to detect incomplete journal rows superseded by a later run.
    pub fn list_failed_journal_ids_by_group(&self, op_group_id: &str) -> DbResult<Vec<i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT id FROM operation_journal
             WHERE state = 'failed' AND op_group_id = ?1
             ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![op_group_id], |r| r.get::<_, i64>(0))?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(row?);
        }
        Ok(ids)
    }

    pub fn get_journal_entry(&self, id: i64) -> DbResult<Option<JournalRow>> {
        self.conn
            .query_row(
                "SELECT id, op_group_id, op_type, state, host_id, asset_id, file_id,
                        src_storage_id, src_rel_path, dst_storage_id, dst_rel_path,
                        expected_algo, expected_hash, actual_hash, byte_size, error_message,
                        created_at, updated_at
                 FROM operation_journal
                 WHERE id = ?1",
                params![id],
                |r| {
                    Ok(JournalRow {
                        id: r.get(0)?,
                        op_group_id: r.get(1)?,
                        op_type: r.get(2)?,
                        state: r.get(3)?,
                        host_id: r.get(4)?,
                        asset_id: r.get(5)?,
                        file_id: r.get(6)?,
                        src_storage_id: r.get(7)?,
                        src_rel_path: r.get(8)?,
                        dst_storage_id: r.get(9)?,
                        dst_rel_path: r.get(10)?,
                        expected_algo: r.get(11)?,
                        expected_hash: r.get(12)?,
                        actual_hash: r.get(13)?,
                        byte_size: r.get(14)?,
                        error_message: r.get(15)?,
                        created_at: r.get(16)?,
                        updated_at: r.get(17)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    /// Check whether a content hash is already present anywhere on `storage_id` (even under a different path).
    pub fn has_present_content_hash_on_storage(
        &self,
        storage_id: &str,
        hash_hex: &str,
    ) -> DbResult<bool> {
        // Drive from `contents(hash_algo, hash_hex)` unique index into the covering index
        // `idx_files_presence_content_storage(presence, content_id, storage_id)` to avoid
        // scanning all files on `storage_id` per journal entry.
        let hit: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1
                 FROM contents c
                 CROSS JOIN files f
                 WHERE c.hash_algo IN ('blake3', 'sha256')
                   AND c.hash_hex = ?2
                   AND f.presence = 'present'
                   AND f.content_id = c.id
                   AND f.storage_id = ?1
                 LIMIT 1",
                params![storage_id, hash_hex],
                |r| r.get(0),
            )
            .optional()?;
        Ok(hit.is_some())
    }

    /// Batch-update multiple `operation_journal` entries inside a single SQLite transaction.
    pub fn batch_update_journal_states(
        &mut self,
        updates: &[(i64, &str, Option<&str>, Option<&str>)],
    ) -> DbResult<usize> {
        if updates.is_empty() {
            return Ok(0);
        }
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;
        let mut changed = 0usize;
        {
            let mut stmt = tx.prepare(
                "UPDATE operation_journal
                 SET state = ?1,
                     actual_hash = COALESCE(?2, actual_hash),
                     error_message = COALESCE(?3, error_message),
                     updated_at = ?4
                 WHERE id = ?5",
            )?;
            for (id, state, actual_hash, error_message) in updates {
                changed += stmt.execute(params![state, actual_hash, error_message, now, id])?;
            }
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Return `(role, presence)` for a cataloged file at `(storage_id, rel_path)`, if any.
    pub fn get_file_role_and_presence(
        &self,
        storage_id: &str,
        rel_path: &str,
    ) -> DbResult<Option<(String, String)>> {
        self.conn
            .query_row(
                "SELECT role, presence FROM files WHERE storage_id = ?1 AND rel_path = ?2",
                params![storage_id, rel_path],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn has_present_file_at(
        &self,
        storage_id: &str,
        rel_path: &str,
        expected_hash: Option<&str>,
    ) -> DbResult<bool> {
        let found: Option<i64> = if let Some(hash) = expected_hash.filter(|h| !h.is_empty()) {
            self.conn
                .query_row(
                    "SELECT 1
                     FROM files f
                     JOIN contents c ON c.id = f.content_id
                     WHERE f.storage_id = ?1
                       AND f.rel_path = ?2
                       AND f.presence = 'present'
                       AND c.hash_hex = ?3
                     LIMIT 1",
                    params![storage_id, rel_path, hash],
                    |r| r.get(0),
                )
                .optional()?
        } else {
            self.conn
                .query_row(
                    "SELECT 1
                     FROM files
                     WHERE storage_id = ?1
                       AND rel_path = ?2
                       AND presence = 'present'
                     LIMIT 1",
                    params![storage_id, rel_path],
                    |r| r.get(0),
                )
                .optional()?
        };
        Ok(found.is_some())
    }

    /// Select present files whose `content_id` does not yet exist on the destination logical
    /// backup domain (`dst_domain`), deduplicated per `content_id` preferring `hot` > `warm` > `archive` > `inbox` > `backup`.
    /// Supports optional `src_storage_filter` and boundary-aware `src_path_prefix` (`storage:path`).
    /// When `skip_exported` is true, `role = 'exported'` derivative files are omitted **only** when
    /// their parent `asset_id` already has a present non-exported original backed up on `dst_domain` (Fail Closed).
    #[allow(clippy::too_many_arguments)]
    pub fn select_sync_backup_candidates(
        &self,
        dst_storage_id: &str,
        dst_domain: &str,
        src_storage_filter: Option<&str>,
        src_path_prefix: Option<&str>,
        include_sidecars: bool,
        skip_exported: bool,
        limit: Option<usize>,
    ) -> DbResult<Vec<SyncBackupCandidateRow>> {
        self.select_sync_backup_candidates_filtered(
            dst_storage_id,
            dst_domain,
            src_storage_filter,
            src_path_prefix,
            None,
            None,
            include_sidecars,
            skip_exported,
            limit,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn select_sync_backup_candidates_filtered(
        &self,
        dst_storage_id: &str,
        dst_domain: &str,
        src_storage_filter: Option<&str>,
        src_path_prefix: Option<&str>,
        path_contains: Option<&str>,
        path_regex: Option<&str>,
        include_sidecars: bool,
        skip_exported: bool,
        limit: Option<usize>,
    ) -> DbResult<Vec<SyncBackupCandidateRow>> {
        let compiled_rx = path_regex.map(compile_path_regex).transpose()?;
        let mut sql = String::from(
            "SELECT f.id, f.asset_id, f.content_id, f.storage_id, s.tier, f.rel_path,
                    f.file_name, f.file_stem, f.ext, f.byte_size, f.mtime_ns, f.ctime_ns,
                    c.media_kind, c.format, f.role, c.hash_algo, c.hash_hex, c.partial_hash
             FROM files f
             JOIN storages s ON s.id = f.storage_id
             JOIN contents c ON c.id = f.content_id
             WHERE f.presence = 'present'
               AND f.content_id IS NOT NULL
               AND f.role NOT IN ('quarantined', 'trashed', 'deleted')
               AND f.storage_id != ?
               AND NOT EXISTS (
                   SELECT 1
                   FROM files fb
                   JOIN storages sb ON sb.id = fb.storage_id
                   WHERE fb.content_id = f.content_id
                     AND fb.presence = 'present'
                     AND (fb.storage_id = ? OR (sb.tier = 'backup' AND COALESCE(NULLIF(TRIM(sb.backup_domain), ''), NULLIF(TRIM(sb.failure_domain), ''), sb.id) = ?))
               )",
        );
        let mut binds: Vec<rusqlite::types::Value> = vec![
            dst_storage_id.to_string().into(),
            dst_storage_id.to_string().into(),
            dst_domain.to_string().into(),
        ];
        if !include_sidecars {
            sql.push_str(" AND f.role != 'sidecar'");
        }
        if skip_exported {
            sql.push_str(
                " AND NOT (
                    f.role = 'exported'
                    AND f.asset_id IS NOT NULL
                    AND EXISTS (
                        SELECT 1
                        FROM files fo
                        JOIN storages so ON so.id = fo.storage_id
                        WHERE fo.asset_id = f.asset_id
                          AND fo.presence = 'present'
                          AND fo.role NOT IN ('exported', 'sidecar', 'quarantined', 'trashed', 'deleted')
                          AND (fo.storage_id = ? OR (so.tier = 'backup' AND COALESCE(NULLIF(TRIM(so.backup_domain), ''), NULLIF(TRIM(so.failure_domain), ''), so.id) = ?))
                    )
                )",
            );
            binds.push(dst_storage_id.to_string().into());
            binds.push(dst_domain.to_string().into());
        }
        if let Some(src) = src_storage_filter {
            sql.push_str(" AND f.storage_id = ?");
            binds.push(src.to_string().into());
        }
        append_target_path_and_contains_sql(
            &mut sql,
            &mut binds,
            "f.rel_path",
            src_path_prefix,
            path_contains,
        );
        sql.push_str(
            " ORDER BY s.priority DESC,
              CASE s.tier
                  WHEN 'hot' THEN 0
                  WHEN 'warm' THEN 1
                  WHEN 'archive' THEN 2
                  WHEN 'inbox' THEN 3
                  ELSE 4
              END ASC, f.id ASC",
        );

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(binds), |r| {
            let mk_str: String = r.get(12)?;
            let media_kind = match mk_str.as_str() {
                "image" => MediaKind::Image,
                "raw" => MediaKind::Raw,
                "video" => MediaKind::Video,
                _ => MediaKind::Other,
            };
            let algo_str: String = r.get(15)?;
            let hash_algo = match algo_str.as_str() {
                "sha256" => HashAlgorithm::Sha256,
                _ => HashAlgorithm::Blake3,
            };
            Ok(SyncBackupCandidateRow {
                file_id: r.get(0)?,
                asset_id: r.get(1)?,
                content_id: r.get(2)?,
                src_storage_id: r.get(3)?,
                src_tier: r.get(4)?,
                rel_path: r.get(5)?,
                file_name: r.get(6)?,
                file_stem: r.get(7)?,
                ext: r.get(8)?,
                byte_size: r.get::<_, i64>(9)?.max(0) as u64,
                mtime_ns: r.get(10)?,
                ctime_ns: r.get(11)?,
                media_kind,
                format: r.get(13)?,
                role: r.get(14)?,
                hash_algo,
                hash_hex: r.get(16)?,
                partial_hash: r.get(17)?,
            })
        })?;

        let mut seen_contents: HashSet<i64> = HashSet::new();
        let mut out = Vec::new();
        for row in rows {
            let item = row?;
            if let Some(ref rx) = compiled_rx {
                let norm = item.rel_path.replace('\\', "/");
                if !rx.is_match(&norm) {
                    continue;
                }
            }
            if seen_contents.insert(item.content_id) {
                out.push(item);
                if let Some(lim) = limit {
                    if lim > 0 && out.len() >= lim {
                        break;
                    }
                }
            }
        }
        Ok(out)
    }

    /// Select present files on a backup storage for disaster/accident restore (`wingpv backup --restore`),
    /// optionally scoped by boundary-aware `path_prefix` (`<backup_storage>:<path>`).
    pub fn select_backup_restore_candidates(
        &self,
        backup_storage_id: &str,
        path_prefix: Option<&str>,
        include_sidecars: bool,
        limit: Option<usize>,
    ) -> DbResult<Vec<SyncBackupCandidateRow>> {
        self.select_backup_restore_candidates_range(
            backup_storage_id,
            path_prefix,
            None,
            None,
            include_sidecars,
            limit,
        )
    }

    /// Select present files on a backup storage for non-destructive restore (`backup --restore`),
    /// optionally filtered by boundary-aware `path_prefix` and capture date bounds (`from_date` / `to_date`).
    #[allow(clippy::too_many_arguments)]
    pub fn select_backup_restore_candidates_range(
        &self,
        backup_storage_id: &str,
        path_prefix: Option<&str>,
        from_date: Option<&str>,
        to_date: Option<&str>,
        include_sidecars: bool,
        limit: Option<usize>,
    ) -> DbResult<Vec<SyncBackupCandidateRow>> {
        self.select_backup_restore_candidates_filtered(
            backup_storage_id,
            path_prefix,
            None,
            None,
            from_date,
            to_date,
            include_sidecars,
            limit,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn select_backup_restore_candidates_filtered(
        &self,
        backup_storage_id: &str,
        path_prefix: Option<&str>,
        path_contains: Option<&str>,
        path_regex: Option<&str>,
        from_date: Option<&str>,
        to_date: Option<&str>,
        include_sidecars: bool,
        limit: Option<usize>,
    ) -> DbResult<Vec<SyncBackupCandidateRow>> {
        let compiled_rx = path_regex.map(compile_path_regex).transpose()?;
        let mut sql = String::from(
            "SELECT f.id, f.asset_id, f.content_id, f.storage_id, s.tier, f.rel_path,
                    f.file_name, f.file_stem, f.ext, f.byte_size, f.mtime_ns, f.ctime_ns,
                    c.media_kind, c.format, f.role, c.hash_algo, c.hash_hex, c.partial_hash
             FROM files f
             JOIN storages s ON s.id = f.storage_id
             JOIN contents c ON c.id = f.content_id
             LEFT JOIN assets a ON a.id = f.asset_id
             WHERE f.storage_id = ?
               AND f.presence = 'present'
               AND f.content_id IS NOT NULL
               AND f.role NOT IN ('quarantined', 'trashed', 'deleted')",
        );
        let mut binds: Vec<rusqlite::types::Value> = vec![backup_storage_id.to_string().into()];
        if !include_sidecars {
            sql.push_str(" AND f.role != 'sidecar'");
        }
        append_target_path_and_contains_sql(
            &mut sql,
            &mut binds,
            "f.rel_path",
            path_prefix,
            path_contains,
        );
        if let Some(from) = from_date.map(str::trim).filter(|s| !s.is_empty()) {
            sql.push_str(" AND a.captured_at >= ?");
            binds.push(from.to_string().into());
        }
        if let Some(to) = to_date.map(str::trim).filter(|s| !s.is_empty()) {
            sql.push_str(" AND a.captured_at <= ?");
            binds.push(to.to_string().into());
        }
        sql.push_str(" ORDER BY f.rel_path ASC, f.id ASC");
        if compiled_rx.is_none() {
            if let Some(lim) = limit {
                if lim > 0 {
                    sql.push_str(" LIMIT ?");
                    binds.push((lim as i64).into());
                }
            }
        }

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(binds), |r| {
            let mk_str: String = r.get(12)?;
            let media_kind = match mk_str.as_str() {
                "image" => MediaKind::Image,
                "raw" => MediaKind::Raw,
                "video" => MediaKind::Video,
                _ => MediaKind::Other,
            };
            let algo_str: String = r.get(15)?;
            let hash_algo = match algo_str.as_str() {
                "sha256" => HashAlgorithm::Sha256,
                _ => HashAlgorithm::Blake3,
            };
            Ok(SyncBackupCandidateRow {
                file_id: r.get(0)?,
                asset_id: r.get(1)?,
                content_id: r.get(2)?,
                src_storage_id: r.get(3)?,
                src_tier: r.get(4)?,
                rel_path: r.get(5)?,
                file_name: r.get(6)?,
                file_stem: r.get(7)?,
                ext: r.get(8)?,
                byte_size: r.get::<_, i64>(9)?.max(0) as u64,
                mtime_ns: r.get(10)?,
                ctime_ns: r.get(11)?,
                media_kind,
                format: r.get(13)?,
                role: r.get(14)?,
                hash_algo,
                hash_hex: r.get(16)?,
                partial_hash: r.get(17)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            let item = row?;
            if let Some(ref rx) = compiled_rx {
                let norm = item.rel_path.replace('\\', "/");
                if !rx.is_match(&norm) {
                    continue;
                }
            }
            out.push(item);
            if let Some(lim) = limit {
                if lim > 0 && out.len() >= lim {
                    break;
                }
            }
        }
        Ok(out)
    }

    /// Atomically register a file restored from backup onto `dst_storage_id`, preserving its
    /// `asset_id` and `content_id`, and commit its `operation_journal` row.
    pub fn register_restored_backup_file(
        &mut self,
        dst_storage_id: &str,
        src: &SyncBackupCandidateRow,
        restored_mtime_ns: i64,
        journal_id: Option<i64>,
    ) -> DbResult<i64> {
        let now = Utc::now().to_rfc3339();
        let restored_role = if src.role == "backup" {
            "original"
        } else {
            src.role.as_str()
        };
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO files (
                storage_id, rel_path, file_name, file_stem, ext, byte_size, mtime_ns, ctime_ns,
                content_id, asset_id, role, presence, last_seen_at, last_verified_at,
                created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'present', ?12, ?12, ?12, ?12)
             ON CONFLICT(storage_id, rel_path) DO UPDATE SET
                byte_size = excluded.byte_size,
                mtime_ns = excluded.mtime_ns,
                content_id = excluded.content_id,
                asset_id = COALESCE(excluded.asset_id, files.asset_id),
                role = excluded.role,
                presence = 'present',
                last_seen_at = excluded.last_seen_at,
                last_verified_at = excluded.last_verified_at,
                updated_at = excluded.updated_at",
            params![
                dst_storage_id,
                src.rel_path,
                src.file_name,
                src.file_stem,
                src.ext,
                src.byte_size as i64,
                restored_mtime_ns,
                src.ctime_ns,
                src.content_id,
                src.asset_id,
                restored_role,
                now,
            ],
        )?;
        let file_id: i64 = tx.query_row(
            "SELECT id FROM files WHERE storage_id = ?1 AND rel_path = ?2",
            params![dst_storage_id, src.rel_path],
            |r| r.get(0),
        )?;
        if let Some(jid) = journal_id {
            tx.execute(
                "UPDATE operation_journal SET state = 'committed', updated_at = ?1 WHERE id = ?2",
                params![now, jid],
            )?;
        }
        bump_catalog_generation_conn(&tx)?;
        tx.commit()?;
        Ok(file_id)
    }

    /// Select present files with recorded hashes on a storage for integrity verification,
    /// prioritized by never-verified first, then oldest `last_verified_at`.
    pub fn select_verify_candidates(
        &self,
        storage_id: &str,
        older_than_iso: Option<&str>,
        limit: Option<usize>,
    ) -> DbResult<Vec<VerifyCandidateRow>> {
        self.select_verify_candidates_with_path(storage_id, None, older_than_iso, limit)
    }

    /// Select present files with recorded hashes on a storage (optionally scoped to a single
    /// file or folder prefix via boundary-aware matching) for integrity verification.
    pub fn select_verify_candidates_with_path(
        &self,
        storage_id: &str,
        path_prefix: Option<&str>,
        older_than_iso: Option<&str>,
        limit: Option<usize>,
    ) -> DbResult<Vec<VerifyCandidateRow>> {
        let mut sql = String::from(
            "SELECT f.id, f.asset_id, f.content_id, f.storage_id, f.rel_path,
                    f.byte_size, f.mtime_ns, c.hash_algo, c.hash_hex, f.last_verified_at
             FROM files f
             JOIN contents c ON c.id = f.content_id
             WHERE f.storage_id = ?
               AND f.presence = 'present'
               AND f.content_id IS NOT NULL",
        );
        let mut binds: Vec<rusqlite::types::Value> = vec![storage_id.to_string().into()];
        if let Some(raw_prefix) = path_prefix {
            let norm = raw_prefix.replace('\\', "/");
            let trimmed = norm.trim_matches('/');
            if !trimmed.is_empty() {
                let like_dir = escape_like_prefix_dir(trimmed);
                sql.push_str(
                    " AND (LOWER(f.rel_path) = LOWER(?) OR LOWER(f.rel_path) LIKE LOWER(?) ESCAPE '\\')",
                );
                binds.push(trimmed.to_string().into());
                binds.push(like_dir.into());
            }
        }
        if let Some(cutoff) = older_than_iso {
            sql.push_str(" AND (f.last_verified_at IS NULL OR f.last_verified_at < ?)");
            binds.push(cutoff.to_string().into());
        }
        sql.push_str(
            " ORDER BY CASE WHEN f.last_verified_at IS NULL THEN 0 ELSE 1 END,
                       f.last_verified_at ASC, f.id ASC",
        );
        if let Some(lim) = limit {
            if lim > 0 {
                sql.push_str(" LIMIT ?");
                binds.push((lim as i64).into());
            }
        }

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(binds), |r| {
            let algo_str: String = r.get(7)?;
            let hash_algo = match algo_str.as_str() {
                "sha256" => HashAlgorithm::Sha256,
                _ => HashAlgorithm::Blake3,
            };
            Ok(VerifyCandidateRow {
                file_id: r.get(0)?,
                asset_id: r.get(1)?,
                content_id: r.get(2)?,
                storage_id: r.get(3)?,
                rel_path: r.get(4)?,
                byte_size: r.get::<_, i64>(5)?.max(0) as u64,
                mtime_ns: r.get(6)?,
                hash_algo,
                expected_hash: r.get(8)?,
                last_verified_at: r.get(9)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }


    /// Batch-update `last_verified_at` and `last_seen_at` for verified-healthy files.
    pub fn record_verify_ok_batch(&mut self, file_ids: &[i64]) -> DbResult<u64> {
        if file_ids.is_empty() {
            return Ok(0);
        }
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;
        let mut updated = 0u64;
        {
            let mut stmt = tx.prepare_cached(
                "UPDATE files
                 SET last_verified_at = ?1, last_seen_at = ?1, updated_at = ?1
                 WHERE id = ?2",
            )?;
            for &fid in file_ids {
                updated += stmt.execute(params![now, fid])? as u64;
            }
        }
        tx.commit()?;
        Ok(updated)
    }

    /// Update a file's presence state (e.g. `Corrupted` or `Missing` detected during `verify`).
    pub fn mark_file_presence(&self, file_id: i64, presence: Presence) -> DbResult<()> {
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE files SET presence = ?1, updated_at = ?2 WHERE id = ?3",
            params![presence.as_str(), now, file_id],
        )?;
        advance_summaries(&tx, SummaryChange::Placement)?;
        tx.commit()?;
        Ok(())
    }

    /// Find other present copies of the same `content_id` on other files/storages
    /// so `verify` can immediately tell the user whether a healthy backup copy exists.
    pub fn find_healthy_copies_elsewhere(
        &self,
        content_id: i64,
        exclude_file_id: i64,
    ) -> DbResult<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT storage_id, rel_path
             FROM files
             WHERE content_id = ?1
               AND id != ?2
               AND presence = 'present'
             ORDER BY storage_id ASC, rel_path ASC",
        )?;
        let rows = stmt.query_map(params![content_id, exclude_file_id], |r| {
            Ok(format!(
                "{}:{}",
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    // -------------------------------------------------------------------------
    // Phase 2-3: Quarantine & Restore Records (preserving Asset ID)
    // -------------------------------------------------------------------------

    /// List all present same-path content conflicts across all distinct `(src_storage, dst_storage)`
    /// pairs where `src_storage` is in `managed_src_ids` and `dst_storage` is a different storage.
    pub fn list_all_managed_conflicts(
        &self,
        managed_src_ids: &[&str],
        path_prefix: Option<&str>,
    ) -> DbResult<Vec<(ConflictFileDetail, ConflictFileDetail)>> {
        if managed_src_ids.is_empty() {
            return Ok(Vec::new());
        }
        let managed_set: HashSet<&str> = managed_src_ids.iter().copied().collect();
        let norm_prefix = path_prefix
            .map(|p| p.replace('\\', "/").trim_end_matches('*').to_ascii_lowercase())
            .filter(|p| !p.is_empty());

        let mut stmt = self.conn.prepare(
            "WITH conflict_paths AS (
                 SELECT rel_path
                 FROM files
                 WHERE presence = 'present'
                   AND content_id IS NOT NULL
                 GROUP BY rel_path
                 HAVING MIN(content_id) != MAX(content_id)
             )
             SELECT
                s.id, s.asset_id, s.content_id, s.storage_id, s.rel_path,
                s.role, s.presence, s.byte_size, s.mtime_ns,
                sc.hash_algo, sc.hash_hex, sa.width, sa.height, sa.captured_at, sa.camera_model,
                d.id, d.asset_id, d.content_id, d.storage_id, d.rel_path,
                d.role, d.presence, d.byte_size, d.mtime_ns,
                dc.hash_algo, dc.hash_hex, da.width, da.height, da.captured_at, da.camera_model
             FROM conflict_paths cp
             JOIN files s
               ON s.rel_path = cp.rel_path
              AND s.presence = 'present'
              AND s.content_id IS NOT NULL
             JOIN files d
               ON d.rel_path = cp.rel_path
              AND d.storage_id != s.storage_id
              AND d.presence = 'present'
              AND d.content_id IS NOT NULL
              AND d.content_id != s.content_id
             LEFT JOIN contents sc ON sc.id = s.content_id
             LEFT JOIN assets sa ON sa.id = s.asset_id
             LEFT JOIN contents dc ON dc.id = d.content_id
             LEFT JOIN assets da ON da.id = d.asset_id
             ORDER BY s.storage_id ASC, d.storage_id ASC, s.rel_path ASC",
        )?;

        let rows = stmt.query_map([], |r| {
            let src = ConflictFileDetail {
                file_id: r.get(0)?,
                asset_id: r.get(1)?,
                content_id: r.get(2)?,
                storage_id: r.get(3)?,
                rel_path: r.get(4)?,
                role: r.get(5)?,
                presence: r.get(6)?,
                byte_size: r.get(7)?,
                mtime_ns: r.get(8)?,
                hash_algo: r.get(9)?,
                hash_hex: r.get(10)?,
                width: r.get(11)?,
                height: r.get(12)?,
                captured_at: r.get(13)?,
                camera_model: r.get(14)?,
            };
            let dst = ConflictFileDetail {
                file_id: r.get(15)?,
                asset_id: r.get(16)?,
                content_id: r.get(17)?,
                storage_id: r.get(18)?,
                rel_path: r.get(19)?,
                role: r.get(20)?,
                presence: r.get(21)?,
                byte_size: r.get(22)?,
                mtime_ns: r.get(23)?,
                hash_algo: r.get(24)?,
                hash_hex: r.get(25)?,
                width: r.get(26)?,
                height: r.get(27)?,
                captured_at: r.get(28)?,
                camera_model: r.get(29)?,
            };
            Ok((src, dst))
        })?;

        let mut out = Vec::new();
        for row in rows {
            let (src, dst) = row?;
            if !managed_set.contains(src.storage_id.as_str()) {
                continue;
            }
            if let Some(ref pfx) = norm_prefix {
                if !src.rel_path.to_ascii_lowercase().starts_with(pfx.as_str()) {
                    continue;
                }
            }
            out.push((src, dst));
        }
        Ok(out)
    }

    /// List all present same-path content conflicts between `src_storage_id` and `dst_storage_id`
    /// (where both storages have a present file at the exact same `rel_path` with differing `content_id`).
    /// Optional `path_prefix` filters `rel_path` case-insensitively (`\` normalized to `/`).
    pub fn list_same_path_conflicts(
        &self,
        src_storage_id: &str,
        dst_storage_id: &str,
        path_prefix: Option<&str>,
    ) -> DbResult<Vec<(ConflictFileDetail, ConflictFileDetail)>> {
        let norm_prefix = path_prefix
            .map(|p| p.replace('\\', "/").trim_end_matches('*').to_ascii_lowercase())
            .filter(|p| !p.is_empty());

        let mut stmt = self.conn.prepare(
            "WITH conflict_paths AS (
                 SELECT rel_path
                 FROM files
                 WHERE presence = 'present'
                   AND content_id IS NOT NULL
                   AND storage_id IN (?1, ?2)
                 GROUP BY rel_path
                 HAVING MIN(content_id) != MAX(content_id)
             )
             SELECT
                s.id, s.asset_id, s.content_id, s.storage_id, s.rel_path,
                s.role, s.presence, s.byte_size, s.mtime_ns,
                sc.hash_algo, sc.hash_hex, sa.width, sa.height, sa.captured_at, sa.camera_model,
                d.id, d.asset_id, d.content_id, d.storage_id, d.rel_path,
                d.role, d.presence, d.byte_size, d.mtime_ns,
                dc.hash_algo, dc.hash_hex, da.width, da.height, da.captured_at, da.camera_model
             FROM conflict_paths cp
             JOIN files s
               ON s.storage_id = ?1
              AND s.rel_path = cp.rel_path
              AND s.presence = 'present'
             JOIN files d
               ON d.storage_id = ?2
              AND d.rel_path = cp.rel_path
              AND d.presence = 'present'
             LEFT JOIN contents sc ON sc.id = s.content_id
             LEFT JOIN assets sa ON sa.id = s.asset_id
             LEFT JOIN contents dc ON dc.id = d.content_id
             LEFT JOIN assets da ON da.id = d.asset_id
             WHERE s.content_id IS NOT NULL
               AND d.content_id IS NOT NULL
               AND s.content_id != d.content_id
             ORDER BY s.rel_path ASC",
        )?;

        let rows = stmt.query_map(params![src_storage_id, dst_storage_id], |r| {
            let src = ConflictFileDetail {
                file_id: r.get(0)?,
                asset_id: r.get(1)?,
                content_id: r.get(2)?,
                storage_id: r.get(3)?,
                rel_path: r.get(4)?,
                role: r.get(5)?,
                presence: r.get(6)?,
                byte_size: r.get(7)?,
                mtime_ns: r.get(8)?,
                hash_algo: r.get(9)?,
                hash_hex: r.get(10)?,
                width: r.get(11)?,
                height: r.get(12)?,
                captured_at: r.get(13)?,
                camera_model: r.get(14)?,
            };
            let dst = ConflictFileDetail {
                file_id: r.get(15)?,
                asset_id: r.get(16)?,
                content_id: r.get(17)?,
                storage_id: r.get(18)?,
                rel_path: r.get(19)?,
                role: r.get(20)?,
                presence: r.get(21)?,
                byte_size: r.get(22)?,
                mtime_ns: r.get(23)?,
                hash_algo: r.get(24)?,
                hash_hex: r.get(25)?,
                width: r.get(26)?,
                height: r.get(27)?,
                captured_at: r.get(28)?,
                camera_model: r.get(29)?,
            };
            Ok((src, dst))
        })?;

        let mut out = Vec::new();
        for row in rows {
            let (src, dst) = row?;
            if let Some(ref pfx) = norm_prefix {
                if !src.rel_path.to_ascii_lowercase().starts_with(pfx.as_str()) {
                    continue;
                }
            }
            out.push((src, dst));
        }
        Ok(out)
    }

    /// Fetch detailed metadata for a single cataloged file at `(storage_id, rel_path)`
    /// for conflict inspection and resolution.
    pub fn get_file_conflict_detail(
        &self,
        storage_id: &str,
        rel_path: &str,
    ) -> DbResult<Option<ConflictFileDetail>> {
        self.conn
            .query_row(
                "SELECT f.id, f.asset_id, f.content_id, f.storage_id, f.rel_path,
                        f.role, f.presence, f.byte_size, f.mtime_ns,
                        c.hash_algo, c.hash_hex,
                        a.width, a.height, a.captured_at, a.camera_model
                 FROM files f
                 LEFT JOIN contents c ON c.id = f.content_id
                 LEFT JOIN assets a ON a.id = f.asset_id
                 WHERE f.storage_id = ?1 AND f.rel_path = ?2",
                params![storage_id, rel_path],
                |r| {
                    Ok(ConflictFileDetail {
                        file_id: r.get(0)?,
                        asset_id: r.get(1)?,
                        content_id: r.get(2)?,
                        storage_id: r.get(3)?,
                        rel_path: r.get(4)?,
                        role: r.get(5)?,
                        presence: r.get(6)?,
                        byte_size: r.get(7)?,
                        mtime_ns: r.get(8)?,
                        hash_algo: r.get(9)?,
                        hash_hex: r.get(10)?,
                        width: r.get(11)?,
                        height: r.get(12)?,
                        captured_at: r.get(13)?,
                        camera_model: r.get(14)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    /// Atomically record a conflict resolution where `src_file_id` was safely quarantined and
    /// replaced on disk with a verified copy of the backup's original content.
    #[allow(clippy::too_many_arguments)]
    pub fn commit_conflict_replace_from_backup(
        &mut self,
        quarantine_input: &QuarantineRecordInput,
        src_file_id: i64,
        new_content_id: Option<i64>,
        new_asset_id: Option<i64>,
        new_byte_size: i64,
        new_mtime_ns: i64,
        journal_id: i64,
        actual_hash: &str,
        failed_journal_id: Option<i64>,
    ) -> DbResult<i64> {
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO quarantine_records (
                file_id, asset_id, content_id, orig_storage_id, orig_rel_path, orig_role,
                quarantine_path, hash_algo, hash_hex, byte_size, reason, status, quarantined_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'quarantined', ?12)",
            params![
                quarantine_input.file_id,
                quarantine_input.asset_id,
                quarantine_input.content_id,
                quarantine_input.orig_storage_id,
                quarantine_input.orig_rel_path,
                quarantine_input.orig_role,
                quarantine_input.quarantine_path,
                quarantine_input.hash_algo,
                quarantine_input.hash_hex,
                quarantine_input.byte_size,
                quarantine_input.reason,
                now,
            ],
        )?;
        let qrec_id = tx.last_insert_rowid();

        tx.execute(
            "UPDATE files
             SET content_id = ?1,
                 asset_id = ?2,
                 byte_size = ?3,
                 mtime_ns = ?4,
                 presence = 'present',
                 last_seen_at = ?5,
                 last_verified_at = ?5,
                 updated_at = ?5
             WHERE id = ?6",
            params![
                new_content_id,
                new_asset_id,
                new_byte_size,
                new_mtime_ns,
                now,
                src_file_id,
            ],
        )?;

        tx.execute(
            "UPDATE operation_journal
             SET state = 'committed', actual_hash = ?1, updated_at = ?2
             WHERE id = ?3",
            params![actual_hash, now, journal_id],
        )?;

        let resolve_note = format!(
            "resolved via resolve-conflict --mode use-backup (quarantine #{qrec_id})"
        );
        if let Some(fid) = failed_journal_id {
            tx.execute(
                "UPDATE operation_journal
                 SET state = 'resolved',
                     error_message = CASE
                         WHEN error_message IS NULL OR error_message = '' THEN ?1
                         ELSE error_message || ' | ' || ?1
                     END,
                     updated_at = ?2
                 WHERE id = ?3 AND state = 'failed'",
                params![resolve_note, now, fid],
            )?;
        }
        // Also close any matching failed backup/copy journal entries for this exact file
        tx.execute(
            "UPDATE operation_journal
             SET state = 'resolved',
                 error_message = CASE
                     WHEN error_message IS NULL OR error_message = '' THEN ?1
                     ELSE error_message || ' | ' || ?1
                 END,
                 updated_at = ?2
             WHERE state = 'failed'
               AND src_storage_id = ?3
               AND src_rel_path = ?4",
            params![
                resolve_note,
                now,
                quarantine_input.orig_storage_id,
                quarantine_input.orig_rel_path
            ],
        )?;

        bump_catalog_generation_conn(&tx)?;
        tx.commit()?;
        Ok(qrec_id)
    }

    /// Atomically update `files.rel_path` / `file_name` / `file_stem` after safely renaming a
    /// conflicting source file in place (preserving `file_id`, `asset_id`, and `content_id`).
    #[allow(clippy::too_many_arguments)]
    pub fn commit_conflict_rename_src(
        &mut self,
        file_id: i64,
        storage_id: &str,
        new_rel_path: &str,
        new_file_name: &str,
        new_file_stem: &str,
        journal_id: i64,
        failed_journal_id: Option<i64>,
    ) -> DbResult<()> {
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;

        let collision: Option<i64> = tx
            .query_row(
                "SELECT id FROM files WHERE storage_id = ?1 AND rel_path = ?2 AND id != ?3",
                params![storage_id, new_rel_path, file_id],
                |r| r.get(0),
            )
            .optional()?;
        if collision.is_some() {
            return Err(DbError::InvalidInput(format!(
                "catalog already has a file at {storage_id}:{new_rel_path}"
            )));
        }

        let old_rel_path: String = tx.query_row(
            "SELECT rel_path FROM files WHERE id = ?1",
            params![file_id],
            |r| r.get(0),
        )?;

        tx.execute(
            "UPDATE files
             SET rel_path = ?1,
                 file_name = ?2,
                 file_stem = ?3,
                 updated_at = ?4
             WHERE id = ?5",
            params![new_rel_path, new_file_name, new_file_stem, now, file_id],
        )?;

        tx.execute(
            "UPDATE operation_journal
             SET state = 'committed', updated_at = ?1
             WHERE id = ?2",
            params![now, journal_id],
        )?;

        let resolve_note = format!(
            "resolved via resolve-conflict --mode rename-src (renamed to {new_rel_path})"
        );
        if let Some(fid) = failed_journal_id {
            tx.execute(
                "UPDATE operation_journal
                 SET state = 'resolved',
                     error_message = CASE
                         WHEN error_message IS NULL OR error_message = '' THEN ?1
                         ELSE error_message || ' | ' || ?1
                     END,
                     updated_at = ?2
                 WHERE id = ?3 AND state = 'failed'",
                params![resolve_note, now, fid],
            )?;
        }
        tx.execute(
            "UPDATE operation_journal
             SET state = 'resolved',
                 error_message = CASE
                     WHEN error_message IS NULL OR error_message = '' THEN ?1
                     ELSE error_message || ' | ' || ?1
                 END,
                 updated_at = ?2
             WHERE state = 'failed'
               AND src_storage_id = ?3
               AND src_rel_path = ?4
               AND id != ?5",
            params![resolve_note, now, storage_id, old_rel_path, journal_id],
        )?;

        bump_catalog_generation_conn(&tx)?;
        tx.commit()?;
        Ok(())
    }

    /// Record a completed file quarantine and update the `files` row to `role = 'quarantined'`,
    /// `presence = 'missing'` in a single atomic transaction (preserving `asset_id`).
    pub fn commit_quarantine_record(&mut self, input: &QuarantineRecordInput) -> DbResult<i64> {
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO quarantine_records (
                file_id, asset_id, content_id, orig_storage_id, orig_rel_path, orig_role,
                quarantine_path, hash_algo, hash_hex, byte_size, reason, status, quarantined_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'quarantined', ?12)",
            params![
                input.file_id,
                input.asset_id,
                input.content_id,
                input.orig_storage_id,
                input.orig_rel_path,
                input.orig_role,
                input.quarantine_path,
                input.hash_algo,
                input.hash_hex,
                input.byte_size,
                input.reason,
                now,
            ],
        )?;
        let rec_id = tx.last_insert_rowid();
        tx.execute(
            "UPDATE files SET role = 'quarantined', presence = 'missing', updated_at = ?1 WHERE id = ?2",
            params![now, input.file_id],
        )?;
        bump_catalog_generation_conn(&tx)?;
        tx.commit()?;
        Ok(rec_id)
    }

    /// Mark a quarantine record as restored and restore the original `files` row (`presence = 'present'`,
    /// `role = orig_role`, preserving `file_id` and `asset_id`).
    pub fn commit_quarantine_restore(&mut self, record_id: i64) -> DbResult<()> {
        self.commit_quarantine_restore_ex(record_id, &RestoreCommitMode::Original, None)?;
        Ok(())
    }

    /// Restore a quarantined file with full support for original path, Vault alternate path/rename,
    /// or external (non-Vault) export, updating `operation_journal` atomically when `journal_id` is given.
    /// Returns the active `files.id` if restored into Vault, or `None` for external export.
    pub fn commit_quarantine_restore_ex(
        &mut self,
        record_id: i64,
        mode: &RestoreCommitMode,
        journal_id: Option<i64>,
    ) -> DbResult<Option<i64>> {
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;
        let (file_id, asset_id, content_id, orig_role): (i64, Option<i64>, i64, String) =
            tx.query_row(
                "SELECT file_id, asset_id, content_id, orig_role FROM quarantine_records WHERE id = ?1",
                params![record_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?;
        let active_file_id = apply_restore_files_update(
            &tx,
            Some(file_id),
            asset_id,
            Some(content_id),
            &orig_role,
            "quarantined",
            mode,
            &now,
        )?;
        tx.execute(
            "UPDATE quarantine_records
             SET status = 'restored', restored_at = ?1
             WHERE id = ?2",
            params![now, record_id],
        )?;
        if let Some(jid) = journal_id {
            tx.execute(
                "UPDATE operation_journal SET state = 'committed', updated_at = ?1 WHERE id = ?2",
                params![now, jid],
            )?;
        }
        bump_catalog_generation_conn(&tx)?;
        tx.commit()?;
        Ok(active_file_id)
    }

    pub fn get_quarantine_record(&self, record_id: i64) -> DbResult<Option<QuarantineRecordRow>> {
        self.conn
            .query_row(
                "SELECT id, file_id, asset_id, content_id, orig_storage_id, orig_rel_path, orig_role,
                        quarantine_path, hash_algo, hash_hex, byte_size, reason, status,
                        quarantined_at, restored_at
                 FROM quarantine_records
                 WHERE id = ?1",
                params![record_id],
                |r| {
                    Ok(QuarantineRecordRow {
                        id: r.get(0)?,
                        file_id: r.get(1)?,
                        asset_id: r.get(2)?,
                        content_id: r.get(3)?,
                        orig_storage_id: r.get(4)?,
                        orig_rel_path: r.get(5)?,
                        orig_role: r.get(6)?,
                        quarantine_path: r.get(7)?,
                        hash_algo: r.get(8)?,
                        hash_hex: r.get(9)?,
                        byte_size: r.get(10)?,
                        reason: r.get(11)?,
                        status: r.get(12)?,
                        quarantined_at: r.get(13)?,
                        restored_at: r.get(14)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_quarantine_records(
        &self,
        only_active: bool,
        limit: Option<usize>,
    ) -> DbResult<Vec<QuarantineRecordRow>> {
        let mut sql = String::from(
            "SELECT id, file_id, asset_id, content_id, orig_storage_id, orig_rel_path, orig_role,
                    quarantine_path, hash_algo, hash_hex, byte_size, reason, status,
                    quarantined_at, restored_at
             FROM quarantine_records",
        );
        if only_active {
            sql.push_str(" WHERE status = 'quarantined'");
        }
        sql.push_str(" ORDER BY id DESC");
        let mut binds: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(lim) = limit {
            if lim > 0 {
                sql.push_str(" LIMIT ?");
                binds.push((lim as i64).into());
            }
        }
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(binds), |r| {
            Ok(QuarantineRecordRow {
                id: r.get(0)?,
                file_id: r.get(1)?,
                asset_id: r.get(2)?,
                content_id: r.get(3)?,
                orig_storage_id: r.get(4)?,
                orig_rel_path: r.get(5)?,
                orig_role: r.get(6)?,
                quarantine_path: r.get(7)?,
                hash_algo: r.get(8)?,
                hash_hex: r.get(9)?,
                byte_size: r.get(10)?,
                reason: r.get(11)?,
                status: r.get(12)?,
                quarantined_at: r.get(13)?,
                restored_at: r.get(14)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Fetch rich per-file catalog details (hash, mtime, verification timestamp, resolution, and all
    /// present copies of the same `content_id` across storages) for `wingpv find --details/--diagnose`.
    pub fn get_file_details_batch(
        &self,
        file_ids: &[i64],
    ) -> DbResult<HashMap<i64, FileDetailRow>> {
        let mut out: HashMap<i64, FileDetailRow> = HashMap::new();
        if file_ids.is_empty() {
            return Ok(out);
        }

        let mut content_ids: HashSet<i64> = HashSet::new();
        for chunk in file_ids.chunks(500) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT f.id, f.content_id, c.hash_algo, c.hash_hex, f.mtime_ns,
                        f.last_seen_at, f.last_verified_at, a.width, a.height
                 FROM files f
                 LEFT JOIN contents c ON c.id = f.content_id
                 LEFT JOIN assets a ON a.id = f.asset_id
                 WHERE f.id IN ({placeholders})"
            );
            let binds: Vec<rusqlite::types::Value> = chunk.iter().map(|&id| id.into()).collect();
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(binds), |r| {
                Ok(FileDetailRow {
                    file_id: r.get(0)?,
                    content_id: r.get(1)?,
                    hash_algo: r.get(2)?,
                    hash_hex: r.get(3)?,
                    mtime_ns: r.get(4)?,
                    last_seen_at: r.get(5)?,
                    last_verified_at: r.get(6)?,
                    width: r.get(7)?,
                    height: r.get(8)?,
                    copies: Vec::new(),
                })
            })?;
            for row in rows {
                let d = row?;
                if let Some(cid) = d.content_id {
                    content_ids.insert(cid);
                }
                out.insert(d.file_id, d);
            }
        }

        if !content_ids.is_empty() {
            let cid_vec: Vec<i64> = content_ids.into_iter().collect();
            let mut copies_by_cid: HashMap<i64, Vec<FileCopyLocation>> = HashMap::new();
            for chunk in cid_vec.chunks(500) {
                let placeholders = vec!["?"; chunk.len()].join(", ");
                let sql = format!(
                    "SELECT f.content_id, f.id, f.storage_id, f.rel_path, f.role, f.presence
                     FROM files f
                     WHERE f.content_id IN ({placeholders})
                       AND f.presence = 'present'
                     ORDER BY f.storage_id ASC, f.rel_path ASC"
                );
                let binds: Vec<rusqlite::types::Value> =
                    chunk.iter().map(|&id| id.into()).collect();
                let mut stmt = self.conn.prepare(&sql)?;
                let rows = stmt.query_map(rusqlite::params_from_iter(binds), |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        FileCopyLocation {
                            file_id: r.get(1)?,
                            storage_id: r.get(2)?,
                            rel_path: r.get(3)?,
                            role: r.get(4)?,
                            presence: r.get(5)?,
                        },
                    ))
                })?;
                for row in rows {
                    let (cid, loc) = row?;
                    copies_by_cid.entry(cid).or_default().push(loc);
                }
            }
            for detail in out.values_mut() {
                if let Some(cid) = detail.content_id {
                    if let Some(locs) = copies_by_cid.get(&cid) {
                        detail.copies = locs.clone();
                    }
                }
            }
        }

        Ok(out)
    }

    /// Count how many `present` copies each `content_id` has across all storages (used for conflict majority-vote hints).
    pub fn count_present_copies_by_content_ids(
        &self,
        content_ids: &[i64],
    ) -> DbResult<HashMap<i64, u64>> {
        let mut out: HashMap<i64, u64> = HashMap::new();
        if content_ids.is_empty() {
            return Ok(out);
        }
        for chunk in content_ids.chunks(500) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT content_id, COUNT(*)
                 FROM files
                 WHERE presence = 'present'
                   AND content_id IN ({placeholders})
                 GROUP BY content_id"
            );
            let binds: Vec<rusqlite::types::Value> = chunk.iter().map(|&id| id.into()).collect();
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(binds), |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?.max(0) as u64))
            })?;
            for row in rows {
                let (cid, cnt) = row?;
                out.insert(cid, cnt);
            }
        }
        Ok(out)
    }

    /// Count how many `present` copies of `content_id` exist across all storages, optionally excluding `exclude_file_id`.
    pub fn count_present_copies_for_content(
        &self,
        content_id: i64,
        exclude_file_id: Option<i64>,
    ) -> DbResult<u64> {
        let count: i64 = match exclude_file_id {
            Some(fid) => self.conn.query_row(
                "SELECT COUNT(*) FROM files WHERE content_id = ?1 AND presence = 'present' AND id != ?2",
                params![content_id, fid],
                |r| r.get(0),
            )?,
            None => self.conn.query_row(
                "SELECT COUNT(*) FROM files WHERE content_id = ?1 AND presence = 'present'",
                params![content_id],
                |r| r.get(0),
            )?,
        };
        Ok(count.max(0) as u64)
    }

    /// Record a file moved into `.wing-photovault-trash/` and mark its `files` row
    /// `role = 'trashed', presence = 'missing'` in a single atomic transaction (preserving `asset_id`).
    pub fn commit_trash_record(
        &mut self,
        input: &TrashRecordInput,
        journal_id: Option<i64>,
    ) -> DbResult<i64> {
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO trash_records (
                file_id, asset_id, content_id, orig_storage_id, orig_rel_path, orig_role,
                trash_path, hash_algo, hash_hex, byte_size, reason, is_last_copy,
                status, trashed_at, expires_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 'trashed', ?13, ?14)",
            params![
                input.file_id,
                input.asset_id,
                input.content_id,
                input.orig_storage_id,
                input.orig_rel_path,
                input.orig_role,
                input.trash_path,
                input.hash_algo,
                input.hash_hex,
                input.byte_size,
                input.reason,
                if input.is_last_copy { 1i64 } else { 0i64 },
                now,
                input.expires_at,
            ],
        )?;
        let rec_id = tx.last_insert_rowid();
        tx.execute(
            "UPDATE files
             SET role = 'trashed', presence = 'missing', updated_at = ?1
             WHERE id = ?2 AND content_id = ?3",
            params![now, input.file_id, input.content_id],
        )?;
        if let Some(jid) = journal_id {
            tx.execute(
                "UPDATE operation_journal SET state = 'committed', updated_at = ?1 WHERE id = ?2",
                params![now, jid],
            )?;
        }
        bump_catalog_generation_conn(&tx)?;
        tx.commit()?;
        Ok(rec_id)
    }

    /// Atomically transition a quarantined file into `trash_records` (`quarantine_records.status = 'trashed'`).
    pub fn commit_quarantine_to_trash(
        &mut self,
        quarantine_id: i64,
        input: &TrashRecordInput,
        journal_id: Option<i64>,
    ) -> DbResult<i64> {
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE quarantine_records
             SET status = 'trashed', restored_at = ?1
             WHERE id = ?2",
            params![now, quarantine_id],
        )?;
        tx.execute(
            "INSERT INTO trash_records (
                file_id, asset_id, content_id, orig_storage_id, orig_rel_path, orig_role,
                trash_path, hash_algo, hash_hex, byte_size, reason, is_last_copy,
                status, trashed_at, expires_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 'trashed', ?13, ?14)",
            params![
                input.file_id,
                input.asset_id,
                input.content_id,
                input.orig_storage_id,
                input.orig_rel_path,
                input.orig_role,
                input.trash_path,
                input.hash_algo,
                input.hash_hex,
                input.byte_size,
                input.reason,
                if input.is_last_copy { 1i64 } else { 0i64 },
                now,
                input.expires_at,
            ],
        )?;
        let rec_id = tx.last_insert_rowid();
        // Only mark the `files` row as trashed if it still belongs to this exact quarantined
        // content (never clobber a healthy replacement row created by `conflict --resolve use-backup`).
        tx.execute(
            "UPDATE files
             SET role = 'trashed', presence = 'missing', updated_at = ?1
             WHERE id = ?2 AND content_id = ?3 AND role = 'quarantined'",
            params![now, input.file_id, input.content_id],
        )?;
        if let Some(jid) = journal_id {
            tx.execute(
                "UPDATE operation_journal SET state = 'committed', updated_at = ?1 WHERE id = ?2",
                params![now, jid],
            )?;
        }
        bump_catalog_generation_conn(&tx)?;
        tx.commit()?;
        Ok(rec_id)
    }

    /// Restore a trashed file back to `presence = 'present'` with its original `role` and `asset_id`.
    pub fn commit_trash_restore(
        &mut self,
        record_id: i64,
        journal_id: Option<i64>,
    ) -> DbResult<()> {
        self.commit_trash_restore_ex(record_id, &RestoreCommitMode::Original, journal_id)?;
        Ok(())
    }

    /// Restore a trashed file with full support for original path, Vault alternate path/rename,
    /// or external (non-Vault) export, updating `operation_journal` atomically when `journal_id` is given.
    /// Returns the active `files.id` if restored into Vault, or `None` for external export.
    pub fn commit_trash_restore_ex(
        &mut self,
        record_id: i64,
        mode: &RestoreCommitMode,
        journal_id: Option<i64>,
    ) -> DbResult<Option<i64>> {
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;
        let (file_id, asset_id, content_id, orig_role): (
            Option<i64>,
            Option<i64>,
            Option<i64>,
            String,
        ) = tx.query_row(
            "SELECT file_id, asset_id, content_id, orig_role FROM trash_records WHERE id = ?1",
            params![record_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        let active_file_id = apply_restore_files_update(
            &tx,
            file_id,
            asset_id,
            content_id,
            &orig_role,
            "trashed",
            mode,
            &now,
        )?;
        tx.execute(
            "UPDATE trash_records
             SET status = 'restored', restored_at = ?1
             WHERE id = ?2",
            params![now, record_id],
        )?;
        if let Some(jid) = journal_id {
            tx.execute(
                "UPDATE operation_journal SET state = 'committed', updated_at = ?1 WHERE id = ?2",
                params![now, jid],
            )?;
        }
        bump_catalog_generation_conn(&tx)?;
        tx.commit()?;
        Ok(active_file_id)
    }

    /// Atomically transition a trashed file back into `quarantine_records` (`trash_records.status = 'quarantined'`).
    /// Works for both records originally moved from quarantine and records put directly via `trash --put`.
    pub fn commit_trash_to_quarantine(
        &mut self,
        trash_id: i64,
        quarantine_path: &str,
        journal_id: Option<i64>,
    ) -> DbResult<i64> {
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;
        struct TrashToQuarantineSrc {
            file_id: Option<i64>,
            asset_id: Option<i64>,
            content_id: Option<i64>,
            orig_storage_id: String,
            orig_rel_path: String,
            orig_role: String,
            hash_algo: String,
            hash_hex: String,
            byte_size: i64,
            reason: String,
        }
        let src = tx.query_row(
            "SELECT file_id, asset_id, content_id, orig_storage_id, orig_rel_path, orig_role,
                    hash_algo, hash_hex, byte_size, reason
             FROM trash_records
             WHERE id = ?1",
            params![trash_id],
            |r| {
                Ok(TrashToQuarantineSrc {
                    file_id: r.get(0)?,
                    asset_id: r.get(1)?,
                    content_id: r.get(2)?,
                    orig_storage_id: r.get(3)?,
                    orig_rel_path: r.get(4)?,
                    orig_role: r.get(5)?,
                    hash_algo: r.get(6)?,
                    hash_hex: r.get(7)?,
                    byte_size: r.get(8)?,
                    reason: r.get(9)?,
                })
            },
        )?;

        let (Some(fid), Some(cid)) = (src.file_id, src.content_id) else {
            return Err(DbError::InvalidInput(format!(
                "trash record #{trash_id} is missing file_id or content_id (cannot transition to quarantine)"
            )));
        };

        let q_reason = src
            .reason
            .strip_prefix("quarantine:")
            .map(str::to_string)
            .unwrap_or_else(|| format!("trash:{}", src.reason));

        tx.execute(
            "UPDATE trash_records
             SET status = 'quarantined', restored_at = ?1
             WHERE id = ?2",
            params![now, trash_id],
        )?;
        tx.execute(
            "INSERT INTO quarantine_records (
                file_id, asset_id, content_id, orig_storage_id, orig_rel_path, orig_role,
                quarantine_path, hash_algo, hash_hex, byte_size, reason, status, quarantined_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'quarantined', ?12)",
            params![
                fid,
                src.asset_id,
                cid,
                src.orig_storage_id,
                src.orig_rel_path,
                src.orig_role,
                quarantine_path,
                src.hash_algo,
                src.hash_hex,
                src.byte_size,
                q_reason,
                now,
            ],
        )?;
        let qrec_id = tx.last_insert_rowid();
        tx.execute(
            "UPDATE files
             SET role = 'quarantined', presence = 'missing', updated_at = ?1
             WHERE id = ?2 AND content_id = ?3 AND role = 'trashed'",
            params![now, fid, cid],
        )?;
        if let Some(jid) = journal_id {
            tx.execute(
                "UPDATE operation_journal SET state = 'committed', updated_at = ?1 WHERE id = ?2",
                params![now, jid],
            )?;
        }
        bump_catalog_generation_conn(&tx)?;
        tx.commit()?;
        Ok(qrec_id)
    }

    /// Atomically mark a trashed file as permanently deleted, remove its `files` row (unless
    /// referenced by `quarantine_records`), clean up orphaned `assets`/`contents`, and commit
    /// its `operation_journal` row.
    pub fn commit_trash_permanent_delete(
        &mut self,
        record_id: i64,
        journal_id: Option<i64>,
    ) -> DbResult<(u64, u64)> {
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;
        let (file_id, asset_id, content_id): (Option<i64>, Option<i64>, Option<i64>) = tx.query_row(
            "SELECT file_id, asset_id, content_id FROM trash_records WHERE id = ?1",
            params![record_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;

        tx.execute(
            "UPDATE trash_records
             SET status = 'deleted', deleted_at = ?1, file_id = NULL, asset_id = NULL, content_id = NULL
             WHERE id = ?2",
            params![now, record_id],
        )?;

        let mut target_asset_id = asset_id;
        if let (Some(fid), Some(cid)) = (file_id, content_id) {
            // Only remove/mark the `files` row if it STILL points to this exact trashed content.
            // If `conflict --resolve use-backup` reused `files.id` for the healthy restored file,
            // its `content_id` differs (and `role != 'trashed'`), so we MUST NOT touch it!
            let row_asset_id: Option<Option<i64>> = tx
                .query_row(
                    "SELECT asset_id FROM files WHERE id = ?1 AND content_id = ?2 AND role = 'trashed' LIMIT 1",
                    params![fid, cid],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(fid_asset_id) = row_asset_id {
                if target_asset_id.is_none() {
                    target_asset_id = fid_asset_id;
                }
                tx.execute(
                    "UPDATE operation_journal SET file_id = NULL WHERE file_id = ?1",
                    params![fid],
                )?;
                let has_quarantine_ref: bool = tx
                    .query_row(
                        "SELECT 1 FROM quarantine_records WHERE file_id = ?1 LIMIT 1",
                        params![fid],
                        |_| Ok(()),
                    )
                    .optional()?
                    .is_some();
                if has_quarantine_ref {
                    tx.execute(
                        "UPDATE files SET role = 'deleted', presence = 'missing', updated_at = ?1 WHERE id = ?2 AND content_id = ?3 AND role = 'trashed'",
                        params![now, fid, cid],
                    )?;
                } else {
                    tx.execute(
                        "DELETE FROM files WHERE id = ?1 AND content_id = ?2 AND role = 'trashed'",
                        params![fid, cid],
                    )?;
                }
            }
        }

        // Targeted O(log N) orphan cleanup for ONLY the affected asset_id / content_id instead of
        // full-table scans over `assets`, `contents`, and `operation_journal` on every deleted file.
        let mut deleted_orphan_assets = 0u64;
        if let Some(aid) = target_asset_id {
            let still_referenced: bool = tx
                .query_row(
                    "SELECT 1 FROM files WHERE asset_id = ?1
                     UNION ALL
                     SELECT 1 FROM quarantine_records WHERE asset_id = ?1
                     UNION ALL
                     SELECT 1 FROM trash_records WHERE status = 'trashed' AND asset_id = ?1
                     LIMIT 1",
                    params![aid],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if !still_referenced {
                tx.execute(
                    "UPDATE operation_journal SET asset_id = NULL WHERE asset_id = ?1",
                    params![aid],
                )?;
                deleted_orphan_assets = tx.execute(
                    "DELETE FROM assets WHERE id = ?1",
                    params![aid],
                )? as u64;
            }
        }

        let mut deleted_orphan_contents = 0u64;
        if let Some(cid) = content_id {
            let still_referenced: bool = tx
                .query_row(
                    "SELECT 1 FROM files WHERE content_id = ?1
                     UNION ALL
                     SELECT 1 FROM quarantine_records WHERE content_id = ?1
                     UNION ALL
                     SELECT 1 FROM trash_records WHERE status = 'trashed' AND content_id = ?1
                     LIMIT 1",
                    params![cid],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if !still_referenced {
                deleted_orphan_contents = tx.execute(
                    "DELETE FROM contents WHERE id = ?1",
                    params![cid],
                )? as u64;
            }
        }

        if let Some(jid) = journal_id {
            tx.execute(
                "UPDATE operation_journal SET state = 'committed', updated_at = ?1 WHERE id = ?2",
                params![now, jid],
            )?;
        }

        bump_catalog_generation_conn(&tx)?;
        tx.commit()?;
        Ok((deleted_orphan_assets, deleted_orphan_contents))
    }

    fn has_trash_table(&self) -> DbResult<bool> {
        let exists: bool = self
            .conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'trash_records' LIMIT 1",
                [],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        Ok(exists)
    }

    pub fn get_trash_record(&self, record_id: i64) -> DbResult<Option<TrashRecordRow>> {
        if !self.has_trash_table()? {
            return Ok(None);
        }
        self.conn
            .query_row(
                "SELECT id, file_id, asset_id, content_id, orig_storage_id, orig_rel_path, orig_role,
                        trash_path, hash_algo, hash_hex, byte_size, reason, is_last_copy,
                        status, trashed_at, expires_at, restored_at, deleted_at
                 FROM trash_records
                 WHERE id = ?1",
                params![record_id],
                |r| {
                    Ok(TrashRecordRow {
                        id: r.get(0)?,
                        file_id: r.get(1)?,
                        asset_id: r.get(2)?,
                        content_id: r.get(3)?,
                        orig_storage_id: r.get(4)?,
                        orig_rel_path: r.get(5)?,
                        orig_role: r.get(6)?,
                        trash_path: r.get(7)?,
                        hash_algo: r.get(8)?,
                        hash_hex: r.get(9)?,
                        byte_size: r.get(10)?,
                        reason: r.get(11)?,
                        is_last_copy: r.get::<_, i64>(12)? != 0,
                        status: r.get(13)?,
                        trashed_at: r.get(14)?,
                        expires_at: r.get(15)?,
                        restored_at: r.get(16)?,
                        deleted_at: r.get(17)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_trash_records(
        &self,
        only_active: bool,
        expired_only: bool,
        now_rfc3339: &str,
        limit: Option<usize>,
    ) -> DbResult<Vec<TrashRecordRow>> {
        if !self.has_trash_table()? {
            return Ok(Vec::new());
        }
        let mut sql = String::from(
            "SELECT id, file_id, asset_id, content_id, orig_storage_id, orig_rel_path, orig_role,
                    trash_path, hash_algo, hash_hex, byte_size, reason, is_last_copy,
                    status, trashed_at, expires_at, restored_at, deleted_at
             FROM trash_records WHERE 1 = 1",
        );
        let mut binds: Vec<rusqlite::types::Value> = Vec::new();
        if only_active {
            sql.push_str(" AND status = 'trashed'");
        }
        if expired_only {
            sql.push_str(" AND expires_at IS NOT NULL AND expires_at <= ?");
            binds.push(now_rfc3339.to_string().into());
        }
        sql.push_str(" ORDER BY id DESC");
        if let Some(lim) = limit {
            if lim > 0 {
                sql.push_str(" LIMIT ?");
                binds.push((lim as i64).into());
            }
        }
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(binds), |r| {
            Ok(TrashRecordRow {
                id: r.get(0)?,
                file_id: r.get(1)?,
                asset_id: r.get(2)?,
                content_id: r.get(3)?,
                orig_storage_id: r.get(4)?,
                orig_rel_path: r.get(5)?,
                orig_role: r.get(6)?,
                trash_path: r.get(7)?,
                hash_algo: r.get(8)?,
                hash_hex: r.get(9)?,
                byte_size: r.get(10)?,
                reason: r.get(11)?,
                is_last_copy: r.get::<_, i64>(12)? != 0,
                status: r.get(13)?,
                trashed_at: r.get(14)?,
                expires_at: r.get(15)?,
                restored_at: r.get(16)?,
                deleted_at: r.get(17)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn trash_summary(&self, now_rfc3339: &str) -> DbResult<TrashSummary> {
        if !self.has_trash_table()? {
            return Ok(TrashSummary::default());
        }
        self.conn
            .query_row(
                "SELECT
                    COUNT(*),
                    COALESCE(SUM(byte_size), 0),
                    COALESCE(SUM(CASE WHEN expires_at IS NOT NULL AND expires_at <= ?1 THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN expires_at IS NOT NULL AND expires_at <= ?1 THEN byte_size ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN is_last_copy != 0 THEN 1 ELSE 0 END), 0)
                 FROM trash_records
                 WHERE status = 'trashed'",
                params![now_rfc3339],
                |r| {
                    Ok(TrashSummary {
                        trashed_count: r.get::<_, i64>(0)?.max(0) as u64,
                        trashed_bytes: r.get::<_, i64>(1)?.max(0) as u64,
                        expired_count: r.get::<_, i64>(2)?.max(0) as u64,
                        expired_bytes: r.get::<_, i64>(3)?.max(0) as u64,
                        last_copy_count: r.get::<_, i64>(4)?.max(0) as u64,
                    })
                },
            )
            .map_err(Into::into)
    }

    /// Stream all present files of a storage (with hash + metadata) to a callback as `ScanManifestRecord`s.
    /// Avoids loading the entire catalog into memory (32-bit and million-file safe).
    pub fn stream_storage_manifest<F>(
        &self,
        storage_id: &str,
        mut on_record: F,
    ) -> DbResult<u64>
    where
        F: FnMut(ScanManifestRecord) -> std::io::Result<()>,
    {
        let mut stmt = self.conn.prepare(
            "SELECT f.storage_id, f.rel_path, f.file_name, f.file_stem, f.ext,
                    f.byte_size, f.mtime_ns, f.ctime_ns,
                    c.media_kind, c.format, c.hash_algo, c.hash_hex, c.partial_hash,
                    m.extractor, m.captured_at, m.captured_subsec,
                    m.camera_make, m.camera_model, m.camera_serial,
                    m.lens_model_raw, m.lens_model,
                    m.focal_length_mm, m.focal_length_35mm, m.f_number,
                    m.shutter_speed_s, m.shutter_speed_str, m.iso, m.exposure_bias,
                    m.width, m.height, m.orientation, m.gps_lat, m.gps_lon,
                    m.duration_ms, m.fps
             FROM files f
             JOIN contents c ON c.id = f.content_id
             LEFT JOIN content_metadata m ON m.content_id = c.id
             WHERE f.storage_id = ?1 AND f.presence = 'present'
             ORDER BY f.id ASC",
        )?;

        let mut rows = stmt.query(params![storage_id])?;
        let mut count = 0u64;

        while let Some(r) = rows.next()? {
            let kind_str: String = r.get(8)?;
            let media_kind = match kind_str.as_str() {
                "image" => MediaKind::Image,
                "raw" => MediaKind::Raw,
                "video" => MediaKind::Video,
                _ => MediaKind::Other,
            };
            let algo_str: String = r.get(10)?;
            let hash_algo = match algo_str.as_str() {
                "sha256" => HashAlgorithm::Sha256,
                _ => HashAlgorithm::Blake3,
            };
            let extractor: Option<String> = r.get(13)?;
            let metadata = extractor.map(|ext_name| ExtractedMetadata {
                extractor: ext_name,
                captured_at: r.get(14).unwrap_or(None),
                captured_subsec: r.get(15).unwrap_or(None),
                camera_make: r.get(16).unwrap_or(None),
                camera_model: r.get(17).unwrap_or(None),
                camera_serial: r.get(18).unwrap_or(None),
                lens_model_raw: r.get(19).unwrap_or(None),
                lens_model: r.get(20).unwrap_or(None),
                focal_length_mm: r.get(21).unwrap_or(None),
                focal_length_35mm: r.get(22).unwrap_or(None),
                f_number: r.get(23).unwrap_or(None),
                shutter_speed_s: r.get(24).unwrap_or(None),
                shutter_speed_str: r.get(25).unwrap_or(None),
                iso: r.get(26).unwrap_or(None),
                exposure_bias: r.get(27).unwrap_or(None),
                width: r.get(28).unwrap_or(None),
                height: r.get(29).unwrap_or(None),
                orientation: r.get(30).unwrap_or(None),
                gps_lat: r.get(31).unwrap_or(None),
                gps_lon: r.get(32).unwrap_or(None),
                duration_ms: r.get(33).unwrap_or(None),
                fps: r.get(34).unwrap_or(None),
                raw_json: None,
            });

            let rec = ScanManifestRecord {
                storage_id: r.get(0)?,
                rel_path: r.get(1)?,
                file_name: r.get(2)?,
                file_stem: r.get(3)?,
                ext: r.get(4)?,
                byte_size: r.get::<_, i64>(5)? as u64,
                mtime_ns: r.get(6)?,
                ctime_ns: r.get(7)?,
                media_kind,
                format: r.get(9)?,
                hash_algo,
                hash_hex: r.get(11)?,
                partial_hash: r.get(12)?,
                metadata,
            };

            on_record(rec)?;
            count += 1;
        }

        Ok(count)
    }

    pub fn status(&self) -> DbResult<StatusReport> {
        if let Some(cached) = self.read_summary_cache::<StatusReport>("status")? {
            return Ok(cached);
        }
        self.status_uncached()
    }

    pub fn status_uncached(&self) -> DbResult<StatusReport> {
        let schema_version: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |r| r.get(0),
        )?;
        let total_assets: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM assets", [], |r| r.get(0))?;
        let total_contents: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM contents", [], |r| r.get(0))?;
        let total_present_files: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM files WHERE presence = 'present'",
            [],
            |r| r.get(0),
        )?;
        let total_missing_files: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM files WHERE presence = 'missing'",
            [],
            |r| r.get(0),
        )?;
        let total_present_bytes: i64 = self.conn.query_row(
            "SELECT COALESCE(SUM(byte_size), 0) FROM files WHERE presence = 'present'",
            [],
            |r| r.get(0),
        )?;
        let storages = self.storage_stats(true)?;

        Ok(StatusReport {
            schema_version,
            total_assets,
            total_contents,
            total_present_files,
            total_missing_files,
            total_present_bytes,
            storages,
        })
    }

    /// Build a cross-storage content coverage & overlap matrix across all non-quarantine storages.
    ///
    /// Groups every unique present content by the exact set of storages holding it, so callers
    /// (CLI text/JSON, SVG ribbon diagram, or future GUI) can immediately visualize:
    /// - backup coverage & 2+ failure-domain (3-2-1) coverage
    /// - local overlaps across Hot / Warm / Archive drives
    /// - unbacked contents protruding beyond backup coverage
    pub fn storage_coverage_matrix(&self) -> DbResult<StorageCoverageReport> {
        if let Some(cached) = self.read_summary_cache::<StorageCoverageReport>("coverage")? {
            return Ok(cached);
        }
        self.storage_coverage_matrix_uncached()
    }

    fn coverage_storages(&self) -> DbResult<Vec<StorageCoverageStorage>> {
        // 1. Load non-quarantine storages ordered: backup rows first, then priority DESC, id ASC.
        let mut st_stmt = self.conn.prepare(
            "SELECT s.id, s.tier, s.media_type, s.priority,
                    COALESCE(NULLIF(TRIM(s.backup_domain), ''), NULLIF(TRIM(s.failure_domain), ''), s.id)
             FROM storages s
             WHERE s.tier != 'quarantine'
             ORDER BY CASE WHEN s.tier = 'backup' THEN 0 ELSE 1 END ASC,
                      s.priority DESC,
                      s.id ASC",
        )?;
        let st_rows = st_stmt.query_map([], |r| {
            let tier: String = r.get(1)?;
            Ok(StorageCoverageStorage {
                storage_id: r.get(0)?,
                is_backup: tier == "backup",
                tier,
                media_type: r.get(2)?,
                priority: r.get(3)?,
                failure_domain: r.get(4)?,
                present_contents: 0,
                total_bytes: 0,
            })
        })?;
        let mut storages: Vec<StorageCoverageStorage> = Vec::new();
        for row in st_rows {
            storages.push(row?);
        }

        Ok(storages)
    }

    pub fn storage_coverage_matrix_uncached(&self) -> DbResult<StorageCoverageReport> {
        let mut storages = self.coverage_storages()?;
        let storage_idx_map: HashMap<String, usize> = storages
            .iter()
            .enumerate()
            .map(|(i, s)| (s.storage_id.clone(), i))
            .collect();

        // 2. Single-pass query: for each present non-quarantined content, collect its distinct storage IDs.
        // We sort storage indices in Rust so the storage-set key is 100% canonical.
        let mut stmt = self.conn.prepare(
            "SELECT f.content_id, c.byte_size, GROUP_CONCAT(DISTINCT f.storage_id)
             FROM files f
             JOIN contents c ON c.id = f.content_id
             JOIN storages s ON s.id = f.storage_id
             WHERE f.presence = 'present'
               AND f.content_id IS NOT NULL
               AND f.role != 'quarantined'
               AND s.tier != 'quarantine'
             GROUP BY f.content_id",
        )?;

        let mut combo_map: HashMap<Vec<usize>, (u64, u64)> = HashMap::new();
        let rows = stmt.query_map([], |r| {
            let byte_size: i64 = r.get(1)?;
            let raw_sids: String = r.get(2)?;
            Ok((byte_size.max(0) as u64, raw_sids))
        })?;

        for row in rows {
            let (byte_size, raw_sids) = row?;
            let mut idxs: Vec<usize> = raw_sids
                .split(',')
                .filter_map(|sid| storage_idx_map.get(sid).copied())
                .collect();
            if idxs.is_empty() {
                continue;
            }
            idxs.sort_unstable();
            idxs.dedup();
            for &i in &idxs {
                storages[i].present_contents += 1;
                storages[i].total_bytes += byte_size;
            }
            let entry = combo_map.entry(idxs).or_insert((0, 0));
            entry.0 += 1;
            entry.1 += byte_size;
        }

        Ok(Self::finish_coverage(storages, combo_map))
    }

    fn finish_coverage(
        storages: Vec<StorageCoverageStorage>,
        combo_map: HashMap<Vec<usize>, (u64, u64)>,
    ) -> StorageCoverageReport {
        let mut total_contents = 0u64;
        let mut total_bytes = 0u64;
        let mut backed_up_contents = 0u64;
        let mut backed_up_bytes = 0u64;
        let mut backed_up_2plus_contents = 0u64;
        let mut unbacked_contents = 0u64;
        let mut unbacked_bytes = 0u64;
        let mut local_overlap_contents = 0u64;
        let mut local_overlap_bytes = 0u64;

        let mut raw_segments: Vec<(usize, StorageCoverageSegment)> =
            Vec::with_capacity(combo_map.len());
        for (idxs, (cnt, bytes)) in combo_map {
            let mut backup_domain_set: HashSet<&str> = HashSet::new();
            let mut local_copy_count = 0u64;
            let mut first_local_idx = usize::MAX;
            let mut storage_ids = Vec::with_capacity(idxs.len());

            for &i in &idxs {
                let st = &storages[i];
                storage_ids.push(st.storage_id.clone());
                if st.is_backup {
                    backup_domain_set.insert(st.failure_domain.as_str());
                } else {
                    local_copy_count += 1;
                    if first_local_idx == usize::MAX {
                        first_local_idx = i;
                    }
                }
            }
            let backup_domains = backup_domain_set.len() as u64;
            let has_backup = backup_domains > 0;

            total_contents += cnt;
            total_bytes += bytes;
            if has_backup {
                backed_up_contents += cnt;
                backed_up_bytes += bytes;
                if backup_domains >= 2 {
                    backed_up_2plus_contents += cnt;
                }
            } else {
                unbacked_contents += cnt;
                unbacked_bytes += bytes;
            }
            if local_copy_count >= 2 {
                local_overlap_contents += cnt;
                local_overlap_bytes += bytes;
            }

            raw_segments.push((
                first_local_idx,
                StorageCoverageSegment {
                    storage_ids,
                    content_count: cnt,
                    total_bytes: bytes,
                    has_backup,
                    backup_domains,
                    local_copy_count,
                },
            ));
        }

        // Order segments cleanly:
        // 1. Backed-up left, unbacked right
        // 2. Primary local storage row index (keeps Hot -> Warm -> Archive -> Backup-only tidy)
        // 3. Local copy count ASC (single-drive block next to overlapping multi-drive block)
        // 4. Larger content_count first
        raw_segments.sort_by(|(idx_a, a), (idx_b, b)| {
            b.has_backup
                .cmp(&a.has_backup)
                .then_with(|| idx_a.cmp(idx_b))
                .then_with(|| a.local_copy_count.cmp(&b.local_copy_count))
                .then_with(|| b.content_count.cmp(&a.content_count))
                .then_with(|| a.storage_ids.cmp(&b.storage_ids))
        });

        let segments = raw_segments.into_iter().map(|(_, s)| s).collect();

        StorageCoverageReport {
            total_contents,
            total_bytes,
            backed_up_contents,
            backed_up_bytes,
            backed_up_2plus_contents,
            unbacked_contents,
            unbacked_bytes,
            local_overlap_contents,
            local_overlap_bytes,
            storages,
            segments,
        }
    }

    pub fn stats(&self) -> DbResult<StatsReport> {
        self.stats_with_options(false)
    }

    pub fn stats_with_options(&self, split_extenders: bool) -> DbResult<StatsReport> {
        self.stats_filtered(&StatsFilter {
            split_extenders,
            ..Default::default()
        })
    }

    pub fn stats_filtered(&self, filter: &StatsFilter) -> DbResult<StatsReport> {
        let key = filter.cache_key("stats", "");
        if let Some(cached) = self.read_summary_cache::<StatsReport>(&key)? {
            return Ok(cached);
        }
        self.stats_filtered_uncached(filter)
    }

    pub fn stats_filtered_uncached(&self, filter: &StatsFilter) -> DbResult<StatsReport> {
        self.stats_with_status(filter, self.status_uncached()?)
    }

    fn stats_with_status(&self, filter: &StatsFilter, st: StatusReport) -> DbResult<StatsReport> {
        let has_filter = filter.has_asset_filter();

        let (
            total_assets,
            total_contents,
            total_present_files,
            total_present_bytes,
            backed_up_contents,
            backed_up_2plus_domains,
            by_backup_domain,
            by_format,
        ) = if !has_filter {
            let present_contents: i64 = self.conn.query_row(
                "SELECT COUNT(DISTINCT f.content_id)
                 FROM files f
                 WHERE f.presence = 'present' AND f.content_id IS NOT NULL",
                [],
                |r| r.get(0),
            )?;
            let backed_up: i64 = self.conn.query_row(
                "SELECT COUNT(DISTINCT f.content_id)
                 FROM files f
                 JOIN storages s ON s.id = f.storage_id
                 WHERE f.presence = 'present' AND f.content_id IS NOT NULL AND s.tier = 'backup'",
                [],
                |r| r.get(0),
            )?;
            let backed_up_2plus: i64 = self.conn.query_row(
                "SELECT COUNT(*) FROM (
                    SELECT f.content_id
                    FROM files f
                    JOIN storages s ON s.id = f.storage_id
                    WHERE f.presence = 'present' AND f.content_id IS NOT NULL AND s.tier = 'backup'
                    GROUP BY f.content_id
                    HAVING COUNT(DISTINCT COALESCE(NULLIF(TRIM(s.backup_domain), ''), NULLIF(TRIM(s.failure_domain), ''), s.id)) >= 2
                 )",
                [],
                |r| r.get(0),
            )?;
            let backup_domains = self.query_buckets(
                "SELECT domain, COUNT(*), COALESCE(SUM(byte_size), 0)
                 FROM (
                    SELECT DISTINCT
                           COALESCE(NULLIF(TRIM(s.backup_domain), ''), NULLIF(TRIM(s.failure_domain), ''), s.id) AS domain,
                           f.content_id,
                           c.byte_size
                    FROM files f
                    JOIN storages s ON s.id = f.storage_id
                    JOIN contents c ON c.id = f.content_id
                    WHERE f.presence = 'present' AND f.content_id IS NOT NULL AND s.tier = 'backup'
                 )
                 GROUP BY domain
                 ORDER BY COUNT(*) DESC, domain ASC",
            )?;
            let fmt_buckets = self.query_buckets(
                "SELECT COALESCE(c.format, 'unknown'), COUNT(*), COALESCE(SUM(f.byte_size), 0)
                 FROM files f
                 LEFT JOIN contents c ON c.id = f.content_id
                 WHERE f.presence = 'present'
                 GROUP BY COALESCE(c.format, 'unknown')
                 ORDER BY COUNT(*) DESC, COALESCE(c.format, 'unknown') DESC",
            )?;
            (
                st.total_assets,
                present_contents,
                st.total_present_files,
                st.total_present_bytes,
                backed_up,
                backed_up_2plus,
                backup_domains,
                fmt_buckets,
            )
        } else {
            let mut w = String::from("WHERE 1=1");
            let mut b: Vec<rusqlite::types::Value> = Vec::new();
            append_stats_asset_where("a", filter, &mut w, &mut b);

            let total_assets: i64 = self.conn.query_row(
                &format!("SELECT COUNT(*) FROM assets a {w}"),
                rusqlite::params_from_iter(b.clone()),
                |r| r.get(0),
            )?;
            let (total_contents, total_present_files, total_present_bytes): (i64, i64, i64) =
                self.conn.query_row(
                    &format!(
                        "SELECT COUNT(DISTINCT f.content_id), COUNT(*), COALESCE(SUM(f.byte_size), 0)
                         FROM files f
                         JOIN assets a ON a.id = f.asset_id
                         {w} AND f.presence = 'present'"
                    ),
                    rusqlite::params_from_iter(b.clone()),
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?;
            let backed_up: i64 = self.conn.query_row(
                &format!(
                    "SELECT COUNT(DISTINCT f.content_id)
                     FROM files f
                     JOIN assets a ON a.id = f.asset_id
                     JOIN storages s ON s.id = f.storage_id
                     {w} AND f.presence = 'present' AND f.content_id IS NOT NULL AND s.tier = 'backup'"
                ),
                rusqlite::params_from_iter(b.clone()),
                |r| r.get(0),
            )?;
            let backed_up_2plus: i64 = self.conn.query_row(
                &format!(
                    "SELECT COUNT(*) FROM (
                        SELECT f.content_id
                        FROM files f
                        JOIN assets a ON a.id = f.asset_id
                        JOIN storages s ON s.id = f.storage_id
                        {w} AND f.presence = 'present' AND f.content_id IS NOT NULL AND s.tier = 'backup'
                        GROUP BY f.content_id
                        HAVING COUNT(DISTINCT COALESCE(NULLIF(TRIM(s.backup_domain), ''), NULLIF(TRIM(s.failure_domain), ''), s.id)) >= 2
                     )"
                ),
                rusqlite::params_from_iter(b.clone()),
                |r| r.get(0),
            )?;
            let backup_domains = self.query_buckets_with_params(
                &format!(
                    "SELECT domain, COUNT(*), COALESCE(SUM(byte_size), 0)
                     FROM (
                        SELECT DISTINCT
                               COALESCE(NULLIF(TRIM(s.backup_domain), ''), NULLIF(TRIM(s.failure_domain), ''), s.id) AS domain,
                               f.content_id,
                               c.byte_size
                        FROM files f
                        JOIN assets a ON a.id = f.asset_id
                        JOIN storages s ON s.id = f.storage_id
                        JOIN contents c ON c.id = f.content_id
                        {w} AND f.presence = 'present' AND f.content_id IS NOT NULL AND s.tier = 'backup'
                     )
                     GROUP BY domain
                     ORDER BY COUNT(*) DESC, domain ASC"
                ),
                b.clone(),
            )?;
            let fmt_buckets = self.query_buckets_with_params(
                &format!(
                    "SELECT COALESCE(c.format, 'unknown'), COUNT(*), COALESCE(SUM(f.byte_size), 0)
                     FROM files f
                     JOIN assets a ON a.id = f.asset_id
                     LEFT JOIN contents c ON c.id = f.content_id
                     {w} AND f.presence = 'present'
                     GROUP BY COALESCE(c.format, 'unknown')
                     ORDER BY COUNT(*) DESC"
                ),
                b,
            )?;
            (
                total_assets,
                total_contents,
                total_present_files,
                total_present_bytes,
                backed_up,
                backed_up_2plus,
                backup_domains,
                fmt_buckets,
            )
        };

        let (by_camera, by_lens) = self.gear_buckets(filter)?;
        Ok(StatsReport {
            total_assets,
            total_contents,
            total_present_files,
            total_present_bytes,
            backed_up_contents,
            backed_up_2plus_domains,
            by_backup_domain,
            by_format,
            by_camera,
            by_lens,
            by_storage: st.storages,
        })
    }

    fn gear_buckets(&self, filter: &StatsFilter) -> DbResult<(Vec<BucketCount>, Vec<BucketCount>)> {
        let mut asset_where = String::from("WHERE 1=1");
        let mut asset_binds: Vec<rusqlite::types::Value> = Vec::new();
        append_stats_asset_where("a", filter, &mut asset_where, &mut asset_binds);

        let by_camera = self.query_buckets_with_params(
            &format!(
                "SELECT COALESCE(a.camera_model, '(unknown)'), COUNT(DISTINCT a.id), 0
                 FROM assets a
                 {asset_where}
                 GROUP BY COALESCE(a.camera_model, '(unknown)')
                 ORDER BY COUNT(DISTINCT a.id) DESC
                 LIMIT 30"
            ),
            asset_binds.clone(),
        )?;

        let by_lens = if !filter.split_extenders {
            self.query_buckets_with_params(
                &format!(
                    "SELECT COALESCE(a.lens_model, '(unknown)'), COUNT(DISTINCT a.id), 0
                     FROM assets a
                     {asset_where}
                     GROUP BY COALESCE(a.lens_model, '(unknown)')
                     ORDER BY COUNT(DISTINCT a.id) DESC
                     LIMIT 30"
                ),
                asset_binds,
            )?
        } else {
            let raw_buckets = self.query_buckets_with_params(
                &format!(
                    "SELECT COALESCE(a.lens_model, '(unknown)'), COUNT(DISTINCT a.id), 0
                     FROM assets a
                     {asset_where}
                     GROUP BY COALESCE(a.lens_model, '(unknown)')"
                ),
                asset_binds,
            )?;
            let mut merged: HashMap<String, i64> = HashMap::new();
            for b in raw_buckets {
                if b.label == "(unknown)" {
                    *merged.entry(b.label).or_insert(0) += b.count;
                } else {
                    let (parent, ext) = split_lens_extender(&b.label);
                    *merged.entry(parent).or_insert(0) += b.count;
                    if let Some(ext_name) = ext {
                        *merged.entry(ext_name).or_insert(0) += b.count;
                    }
                }
            }
            let mut rows: Vec<BucketCount> = merged
                .into_iter()
                .map(|(label, count)| BucketCount {
                    label,
                    count,
                    total_bytes: 0,
                })
                .collect();
            rows.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.label.cmp(&b.label)));
            rows.truncate(30);
            rows
        };

        Ok((by_camera, by_lens))
    }

    /// Yearly asset counts, active shooting days, and top camera/lens per year.
    /// Malformed EXIF timestamps (e.g. `0000-...`) or NULL are grouped into `(unknown)`.
    pub fn stats_by_year(&self) -> DbResult<Vec<YearStatsRow>> {
        self.stats_by_year_with_options(false)
    }

    pub fn stats_by_year_with_options(&self, split_extenders: bool) -> DbResult<Vec<YearStatsRow>> {
        self.stats_by_year_filtered(&StatsFilter {
            split_extenders,
            ..Default::default()
        })
    }

    pub fn stats_by_year_filtered(&self, filter: &StatsFilter) -> DbResult<Vec<YearStatsRow>> {
        const YEAR_EXPR: &str = "CASE WHEN a.captured_at IS NOT NULL AND length(a.captured_at) >= 10 \
             AND substr(a.captured_at, 1, 4) >= '1970' AND substr(a.captured_at, 1, 4) <= '2999' \
             THEN substr(a.captured_at, 1, 4) ELSE '(unknown)' END";
        const DAY_EXPR: &str = "CASE WHEN a.captured_at IS NOT NULL AND length(a.captured_at) >= 10 \
             AND substr(a.captured_at, 1, 4) >= '1970' AND substr(a.captured_at, 1, 4) <= '2999' \
             THEN substr(a.captured_at, 1, 10) ELSE NULL END";

        let mut asset_where = String::from("WHERE 1=1");
        let mut asset_binds: Vec<rusqlite::types::Value> = Vec::new();
        append_stats_asset_where("a", filter, &mut asset_where, &mut asset_binds);

        let mut base_rows: Vec<(String, i64, i64)> = Vec::new();
        {
            let sql = format!(
                "SELECT {YEAR_EXPR} AS yr, COUNT(*), COUNT(DISTINCT {DAY_EXPR})
                 FROM assets a
                 {asset_where}
                 GROUP BY yr
                 ORDER BY CASE WHEN yr = '(unknown)' THEN 1 ELSE 0 END, yr ASC"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(asset_binds.clone()), |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
            for row in rows {
                base_rows.push(row?);
            }
        }

        let mut top_cam_by_year: HashMap<String, (String, i64)> = HashMap::new();
        {
            let sql = format!(
                "SELECT {YEAR_EXPR} AS yr, a.camera_model, COUNT(*)
                 FROM assets a
                 {asset_where} AND a.camera_model IS NOT NULL
                 GROUP BY yr, a.camera_model"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(asset_binds.clone()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))
            })?;
            for row in rows {
                let (yr, cam, cnt) = row?;
                let replace = match top_cam_by_year.get(&yr) {
                    None => true,
                    Some((prev_name, prev_cnt)) => {
                        cnt > *prev_cnt || (cnt == *prev_cnt && cam < *prev_name)
                    }
                };
                if replace {
                    top_cam_by_year.insert(yr, (cam, cnt));
                }
            }
        }

        let mut top_lens_by_year: HashMap<String, (String, i64)> = HashMap::new();
        {
            let sql = format!(
                "SELECT {YEAR_EXPR} AS yr, a.lens_model, COUNT(*)
                 FROM assets a
                 {asset_where} AND a.lens_model IS NOT NULL
                 GROUP BY yr, a.lens_model"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(asset_binds), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))
            })?;
            if !filter.split_extenders {
                for row in rows {
                    let (yr, lens, cnt) = row?;
                    let replace = match top_lens_by_year.get(&yr) {
                        None => true,
                        Some((prev_name, prev_cnt)) => {
                            cnt > *prev_cnt || (cnt == *prev_cnt && lens < *prev_name)
                        }
                    };
                    if replace {
                        top_lens_by_year.insert(yr, (lens, cnt));
                    }
                }
            } else {
                let mut counts: HashMap<(String, String), i64> = HashMap::new();
                for row in rows {
                    let (yr, lens, cnt) = row?;
                    let (parent, _) = split_lens_extender(&lens);
                    *counts.entry((yr, parent)).or_insert(0) += cnt;
                }
                for ((yr, lens), cnt) in counts {
                    let replace = match top_lens_by_year.get(&yr) {
                        None => true,
                        Some((prev_name, prev_cnt)) => {
                            cnt > *prev_cnt || (cnt == *prev_cnt && lens < *prev_name)
                        }
                    };
                    if replace {
                        top_lens_by_year.insert(yr, (lens, cnt));
                    }
                }
            }
        }

        Ok(base_rows
            .into_iter()
            .map(|(year, assets, active_days)| {
                let top_camera = top_cam_by_year.remove(&year).map(|(name, _)| name);
                let top_lens = top_lens_by_year.remove(&year).map(|(name, _)| name);
                YearStatsRow {
                    year,
                    assets,
                    active_days,
                    top_camera,
                    top_lens,
                }
            })
            .collect())
    }

    /// Chronological camera and lens usage timeline (`first_captured`..`last_captured`,
    /// total assets, active shooting days, and most frequent partner lens/camera).
    pub fn gear_history(&self) -> DbResult<GearHistoryReport> {
        self.gear_history_with_options(false)
    }

    pub fn gear_history_with_options(&self, split_extenders: bool) -> DbResult<GearHistoryReport> {
        self.gear_history_filtered(&StatsFilter {
            split_extenders,
            ..Default::default()
        })
    }

    pub fn gear_history_filtered(&self, filter: &StatsFilter) -> DbResult<GearHistoryReport> {
        const VALID_DAY: &str = "CASE WHEN a.captured_at IS NOT NULL AND length(a.captured_at) >= 10 \
             AND substr(a.captured_at, 1, 4) >= '1970' AND substr(a.captured_at, 1, 4) <= '2999' \
             THEN substr(a.captured_at, 1, 10) ELSE NULL END";

        let mut asset_where = String::from("WHERE 1=1");
        let mut asset_binds: Vec<rusqlite::types::Value> = Vec::new();
        append_stats_asset_where("a", filter, &mut asset_where, &mut asset_binds);

        // Compute top partner lens per camera and top partner camera per lens in one pass.
        let mut top_lens_for_cam: HashMap<String, (String, i64)> = HashMap::new();
        let mut top_cam_for_lens: HashMap<String, (String, i64)> = HashMap::new();
        {
            let sql = format!(
                "SELECT a.camera_model, a.lens_model, COUNT(*)
                 FROM assets a
                 {asset_where} AND a.camera_model IS NOT NULL AND a.lens_model IS NOT NULL
                 GROUP BY a.camera_model, a.lens_model"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(asset_binds.clone()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))
            })?;
            if !filter.split_extenders {
                for row in rows {
                    let (cam, lens, cnt) = row?;
                    let update_cam = match top_lens_for_cam.get(&cam) {
                        None => true,
                        Some((prev_name, prev_cnt)) => {
                            cnt > *prev_cnt || (cnt == *prev_cnt && lens < *prev_name)
                        }
                    };
                    if update_cam {
                        top_lens_for_cam.insert(cam.clone(), (lens.clone(), cnt));
                    }
                    let update_lens = match top_cam_for_lens.get(&lens) {
                        None => true,
                        Some((prev_name, prev_cnt)) => {
                            cnt > *prev_cnt || (cnt == *prev_cnt && cam < *prev_name)
                        }
                    };
                    if update_lens {
                        top_cam_for_lens.insert(lens, (cam, cnt));
                    }
                }
            } else {
                let mut cam_parent_counts: HashMap<(String, String), i64> = HashMap::new();
                let mut lens_cam_counts: HashMap<(String, String), i64> = HashMap::new();
                for row in rows {
                    let (cam, lens, cnt) = row?;
                    let (parent, ext) = split_lens_extender(&lens);
                    *cam_parent_counts
                        .entry((cam.clone(), parent.clone()))
                        .or_insert(0) += cnt;
                    *lens_cam_counts.entry((parent, cam.clone())).or_insert(0) += cnt;
                    if let Some(ext_name) = ext {
                        *lens_cam_counts.entry((ext_name, cam)).or_insert(0) += cnt;
                    }
                }
                for ((cam, lens), cnt) in cam_parent_counts {
                    let update_cam = match top_lens_for_cam.get(&cam) {
                        None => true,
                        Some((prev_name, prev_cnt)) => {
                            cnt > *prev_cnt || (cnt == *prev_cnt && lens < *prev_name)
                        }
                    };
                    if update_cam {
                        top_lens_for_cam.insert(cam, (lens, cnt));
                    }
                }
                for ((lens, cam), cnt) in lens_cam_counts {
                    let update_lens = match top_cam_for_lens.get(&lens) {
                        None => true,
                        Some((prev_name, prev_cnt)) => {
                            cnt > *prev_cnt || (cnt == *prev_cnt && cam < *prev_name)
                        }
                    };
                    if update_lens {
                        top_cam_for_lens.insert(lens, (cam, cnt));
                    }
                }
            }
        }

        let mut cameras = Vec::new();
        {
            let sql = format!(
                "SELECT a.camera_model, COUNT(*), COUNT(DISTINCT {VALID_DAY}),
                        MIN({VALID_DAY}), MAX({VALID_DAY})
                 FROM assets a
                 {asset_where} AND a.camera_model IS NOT NULL
                 GROUP BY a.camera_model
                 ORDER BY CASE WHEN MIN({VALID_DAY}) IS NULL THEN 1 ELSE 0 END,
                          MIN({VALID_DAY}) ASC, COUNT(*) DESC, a.camera_model ASC"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(asset_binds.clone()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            })?;
            for row in rows {
                let (name, assets, active_days, first_captured, last_captured) = row?;
                let top_partner = top_lens_for_cam.remove(&name).map(|(p, _)| p);
                cameras.push(GearTimelineRow {
                    name,
                    assets,
                    active_days,
                    first_captured,
                    last_captured,
                    top_partner,
                });
            }
        }

        let mut lenses = Vec::new();
        if !filter.split_extenders {
            let sql = format!(
                "SELECT a.lens_model, COUNT(*), COUNT(DISTINCT {VALID_DAY}),
                        MIN({VALID_DAY}), MAX({VALID_DAY})
                 FROM assets a
                 {asset_where} AND a.lens_model IS NOT NULL
                 GROUP BY a.lens_model
                 ORDER BY CASE WHEN MIN({VALID_DAY}) IS NULL THEN 1 ELSE 0 END,
                          MIN({VALID_DAY}) ASC, COUNT(*) DESC, a.lens_model ASC"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(asset_binds), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            })?;
            for row in rows {
                let (name, assets, active_days, first_captured, last_captured) = row?;
                let top_partner = top_cam_for_lens.remove(&name).map(|(p, _)| p);
                lenses.push(GearTimelineRow {
                    name,
                    assets,
                    active_days,
                    first_captured,
                    last_captured,
                    top_partner,
                });
            }
        } else {
            #[derive(Default)]
            struct SplitLensAgg {
                assets: i64,
                days: HashSet<String>,
                first: Option<String>,
                last: Option<String>,
            }
            impl SplitLensAgg {
                fn add(&mut self, day: Option<&str>, cnt: i64) {
                    self.assets += cnt;
                    if let Some(d) = day {
                        self.days.insert(d.to_string());
                        if self.first.as_deref().is_none_or(|f| d < f) {
                            self.first = Some(d.to_string());
                        }
                        if self.last.as_deref().is_none_or(|l| d > l) {
                            self.last = Some(d.to_string());
                        }
                    }
                }
            }

            let sql = format!(
                "SELECT a.lens_model, {VALID_DAY} AS d, COUNT(*)
                 FROM assets a
                 {asset_where} AND a.lens_model IS NOT NULL
                 GROUP BY a.lens_model, d"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(asset_binds), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?;
            let mut aggs: HashMap<String, SplitLensAgg> = HashMap::new();
            for row in rows {
                let (lens_raw, day_opt, cnt) = row?;
                let (parent, ext) = split_lens_extender(&lens_raw);
                aggs.entry(parent).or_default().add(day_opt.as_deref(), cnt);
                if let Some(ext_name) = ext {
                    aggs.entry(ext_name)
                        .or_default()
                        .add(day_opt.as_deref(), cnt);
                }
            }

            for (name, agg) in aggs {
                let top_partner = top_cam_for_lens.remove(&name).map(|(p, _)| p);
                lenses.push(GearTimelineRow {
                    name,
                    assets: agg.assets,
                    active_days: agg.days.len() as i64,
                    first_captured: agg.first,
                    last_captured: agg.last,
                    top_partner,
                });
            }
            lenses.sort_by(|a, b| {
                a.first_captured
                    .is_none()
                    .cmp(&b.first_captured.is_none())
                    .then_with(|| a.first_captured.cmp(&b.first_captured))
                    .then_with(|| b.assets.cmp(&a.assets))
                    .then_with(|| a.name.cmp(&b.name))
            });
        }

        Ok(GearHistoryReport { cameras, lenses })
    }

    /// Focal-length distribution histogram (actual mm + 35mm-equivalent using EXIF/crop factors).
    pub fn focal_distribution(&self, filter: &StatsFilter) -> DbResult<FocalDistributionReport> {
        self.focal_distribution_with_crops(filter, &HashMap::new())
    }

    /// Focal-length distribution histogram (actual mm + 35mm-equivalent with optional custom crop overrides).
    pub fn focal_distribution_with_crops(
        &self,
        filter: &StatsFilter,
        custom_crop_factors: &HashMap<String, f64>,
    ) -> DbResult<FocalDistributionReport> {
        const BUCKET_DEFS: [(&str, i64, i64); 12] = [
            ("< 24mm", 0, 23),
            ("24-35mm", 24, 35),
            ("36-70mm", 36, 70),
            ("71-135mm", 71, 135),
            ("136-200mm", 136, 200),
            ("201-300mm", 201, 300),
            ("301-400mm", 301, 400),
            ("401-500mm", 401, 500),
            ("501-600mm", 501, 600),
            ("601-800mm", 601, 800),
            ("801-1200mm", 801, 1200),
            ("> 1200mm", 1201, i64::MAX),
        ];

        let mut asset_where =
            String::from("WHERE a.focal_length_mm IS NOT NULL AND a.focal_length_mm > 0");
        let mut asset_binds: Vec<rusqlite::types::Value> = Vec::new();
        append_stats_asset_where("a", filter, &mut asset_where, &mut asset_binds);

        let mut total_with_focal = 0i64;
        let mut actual_sum = 0.0f64;
        let mut actual_min: Option<f64> = None;
        let mut actual_max: Option<f64> = None;
        let mut actual_buckets = [0i64; 12];
        let mut actual_exact_map: HashMap<i64, i64> = HashMap::new();

        let mut eq_resolved = 0i64;
        let mut eq_non_ff = 0i64;
        let mut eq_exif = 0i64;
        let mut eq_crop = 0i64;
        let mut eq_unresolved = 0i64;
        let mut eq_sum = 0.0f64;
        let mut eq_min: Option<f64> = None;
        let mut eq_max: Option<f64> = None;
        let mut eq_buckets = [0i64; 12];
        let mut eq_exact_map: HashMap<i64, i64> = HashMap::new();
        let mut unresolved_cams: HashSet<String> = HashSet::new();
        // (camera_name, source) -> (weighted_crop_sum, count)
        let mut non_ff_crops: HashMap<(String, &'static str), (f64, i64)> = HashMap::new();

        {
            let sql = format!(
                "SELECT a.camera_model, a.focal_length_mm, a.focal_length_35mm, COUNT(*)
                 FROM assets a
                 {asset_where}
                 GROUP BY a.camera_model, a.focal_length_mm, a.focal_length_35mm"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(asset_binds), |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, f64>(1)?,
                    r.get::<_, Option<f64>>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?;
            for row in rows {
                let (cam_opt, focal_mm, exif_35_opt, cnt) = row?;
                if !focal_mm.is_finite() || focal_mm <= 0.0 || cnt <= 0 {
                    continue;
                }

                // Actual focal length accumulation
                total_with_focal += cnt;
                actual_sum += focal_mm * (cnt as f64);
                actual_min = Some(actual_min.map_or(focal_mm, |m| m.min(focal_mm)));
                actual_max = Some(actual_max.map_or(focal_mm, |m| m.max(focal_mm)));
                let mm_round = focal_mm.round() as i64;
                for (idx, &(_, lo, hi)) in BUCKET_DEFS.iter().enumerate() {
                    if mm_round >= lo && mm_round <= hi {
                        actual_buckets[idx] += cnt;
                        break;
                    }
                }
                *actual_exact_map.entry(mm_round).or_insert(0) += cnt;

                // 35mm-equivalent resolution
                match resolve_focal_length_35mm(
                    focal_mm,
                    exif_35_opt,
                    cam_opt.as_deref(),
                    custom_crop_factors,
                ) {
                    Some(res) => {
                        eq_resolved += cnt;
                        eq_sum += res.focal_35mm * (cnt as f64);
                        eq_min = Some(eq_min.map_or(res.focal_35mm, |m| m.min(res.focal_35mm)));
                        eq_max = Some(eq_max.map_or(res.focal_35mm, |m| m.max(res.focal_35mm)));
                        let mm35_round = res.focal_35mm.round() as i64;
                        for (idx, &(_, lo, hi)) in BUCKET_DEFS.iter().enumerate() {
                            if mm35_round >= lo && mm35_round <= hi {
                                eq_buckets[idx] += cnt;
                                break;
                            }
                        }
                        *eq_exact_map.entry(mm35_round).or_insert(0) += cnt;

                        match res.source {
                            Focal35Source::Exif35mm => eq_exif += cnt,
                            Focal35Source::ConfigCrop | Focal35Source::BuiltinCrop => eq_crop += cnt,
                        }

                        if !is_full_frame_crop(res.crop_factor) {
                            eq_non_ff += cnt;
                            let cam_label = cam_opt
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .unwrap_or("unknown")
                                .to_string();
                            let entry = non_ff_crops
                                .entry((cam_label, res.source.as_str()))
                                .or_insert((0.0, 0));
                            entry.0 += res.crop_factor * (cnt as f64);
                            entry.1 += cnt;
                        }
                    }
                    None => {
                        eq_unresolved += cnt;
                        if let Some(c) = cam_opt.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                            unresolved_cams.insert(c.to_string());
                        } else {
                            unresolved_cams.insert("(no camera model)".to_string());
                        }
                    }
                }
            }
        }

        let to_top_exact = |map: HashMap<i64, i64>| -> Vec<FocalExactRow> {
            let mut v: Vec<FocalExactRow> = map
                .into_iter()
                .map(|(focal_mm, count)| FocalExactRow { focal_mm, count })
                .collect();
            v.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.focal_mm.cmp(&b.focal_mm)));
            v.truncate(12);
            v
        };
        let to_buckets = |counts: [i64; 12]| -> Vec<FocalBucketRow> {
            BUCKET_DEFS
                .iter()
                .enumerate()
                .map(|(idx, &(label, _, _))| FocalBucketRow {
                    label: label.to_string(),
                    count: counts[idx],
                })
                .collect()
        };

        let avg_mm = if total_with_focal > 0 {
            Some(actual_sum / (total_with_focal as f64))
        } else {
            None
        };

        let equiv_35mm = if eq_resolved > 0 || eq_unresolved > 0 {
            let mut applied_crop_factors: Vec<CameraCropSummary> = non_ff_crops
                .into_iter()
                .map(|((camera, source), (weighted_sum, count))| CameraCropSummary {
                    camera,
                    crop_factor: ((weighted_sum / (count as f64)) * 100.0).round() / 100.0,
                    source: source.to_string(),
                    count,
                })
                .collect();
            applied_crop_factors
                .sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.camera.cmp(&b.camera)));

            let mut unresolved_cameras: Vec<String> = unresolved_cams.into_iter().collect();
            unresolved_cameras.sort();
            unresolved_cameras.truncate(10);

            Some(Focal35DistributionReport {
                resolved_count: eq_resolved,
                converted_non_ff_count: eq_non_ff,
                exif_35mm_count: eq_exif,
                crop_calculated_count: eq_crop,
                unresolved_count: eq_unresolved,
                unresolved_cameras,
                applied_crop_factors,
                min_mm: eq_min,
                max_mm: eq_max,
                avg_mm: if eq_resolved > 0 {
                    Some(eq_sum / (eq_resolved as f64))
                } else {
                    None
                },
                buckets: to_buckets(eq_buckets),
                top_exact_mm: to_top_exact(eq_exact_map),
            })
        } else {
            None
        };

        Ok(FocalDistributionReport {
            total_with_focal,
            min_mm: actual_min,
            max_mm: actual_max,
            avg_mm,
            buckets: to_buckets(actual_buckets),
            top_exact_mm: to_top_exact(actual_exact_map),
            equiv_35mm,
        })
    }

    /// Read-only duplicate content detection respecting backup & read-only protection invariants.
    ///
    /// Rules (Fail Closed / never treat intentional backups as duplicates):
    /// - A `content_id` with 1 copy on a managed storage and 1 copy on a backup storage is an
    ///   intentional backup, NOT a duplicate.
    /// - Actionable duplicates occur when >= 2 present copies exist on managed non-backup storages
    ///   (`access_mode = 'managed' AND tier != 'backup' AND backup_mode != 'external'`).
    /// - Within-storage duplicates inside `read_only`/`backup`/`external` storages are only shown
    ///   when `filter.include_backups` is `true` or `filter.storage_id` explicitly targets that
    ///   storage, and their files are always marked `protected = true` with `reclaimable_bytes = 0`.
    pub fn find_duplicates(&self, filter: &DuplicateFilter) -> DbResult<DuplicateReport> {
        let compiled_path_regex = filter
            .path_regex
            .as_deref()
            .map(compile_path_regex)
            .transpose()?;
        let mut sql = String::from(
            "SELECT f.content_id, c.hash_algo, c.hash_hex, c.format, c.byte_size,
                    f.id, f.asset_id, f.storage_id, f.rel_path,
                    s.tier, s.access_mode, s.backup_mode, f.role, s.priority
             FROM files f
             JOIN contents c ON c.id = f.content_id
             JOIN storages s ON s.id = f.storage_id
             WHERE f.presence = 'present'
               AND f.content_id IS NOT NULL
               AND f.content_id IN (
                   SELECT f2.content_id
                   FROM files f2
                   WHERE f2.presence = 'present'
                     AND f2.content_id IS NOT NULL",
        );

        // Keep the subquery strictly covered by `idx_files_presence_content_storage (presence, content_id, storage_id)`
        // so SQLite performs a linear covering-index scan without random table lookups or a temp B-tree.
        // Sidecar exclusion (`f.role != 'sidecar'`) is applied on the outer query and `raw_files.len() < 2`
        // discards any group that drops below 2 files after filtering.
        let mut bind_values: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(sid) = &filter.storage_id {
            sql.push_str(" AND f2.storage_id = ?");
            bind_values.push(sid.clone().into());
        }
        sql.push_str(" GROUP BY f2.content_id HAVING COUNT(*) > 1)");

        if !filter.include_sidecars {
            sql.push_str(" AND f.role != 'sidecar'");
        }
        if let Some(sid) = &filter.storage_id {
            sql.push_str(" AND f.storage_id = ?");
            bind_values.push(sid.clone().into());
        }
        if filter.min_bytes > 0 {
            sql.push_str(" AND c.byte_size >= ?");
            bind_values.push((filter.min_bytes.min(i64::MAX as u64) as i64).into());
        }
        sql.push_str(" ORDER BY f.content_id ASC, f.storage_id ASC, f.rel_path ASC, f.id ASC");

        #[derive(Clone)]
        struct RawRow {
            content_id: i64,
            hash_algo: String,
            hash_hex: String,
            format: String,
            byte_size: i64,
            file_id: i64,
            asset_id: Option<i64>,
            storage_id: String,
            rel_path: String,
            tier: String,
            access_mode: String,
            backup_mode: String,
            role: String,
            priority: i32,
        }

        let mut grouped: BTreeMap<i64, Vec<RawRow>> = BTreeMap::new();
        {
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(bind_values), |r| {
                Ok(RawRow {
                    content_id: r.get(0)?,
                    hash_algo: r.get(1)?,
                    hash_hex: r.get(2)?,
                    format: r.get(3)?,
                    byte_size: r.get(4)?,
                    file_id: r.get(5)?,
                    asset_id: r.get(6)?,
                    storage_id: r.get(7)?,
                    rel_path: r.get(8)?,
                    tier: r.get(9)?,
                    access_mode: r.get(10)?,
                    backup_mode: r.get(11)?,
                    role: r.get(12)?,
                    priority: r.get(13)?,
                })
            })?;
            for row in rows {
                let r = row?;
                grouped.entry(r.content_id).or_default().push(r);
            }
        }

        let include_protected_dups = filter.include_backups || filter.storage_id.is_some();
        let mut groups: Vec<DuplicateGroup> = Vec::new();

        for (content_id, raw_files) in grouped {
            if raw_files.len() < 2 {
                continue;
            }
            let mut managed_rows: Vec<&RawRow> = Vec::new();
            let mut protected_by_storage: HashMap<&str, Vec<&RawRow>> = HashMap::new();

            for rf in &raw_files {
                let is_protected = rf.access_mode == "read_only"
                    || rf.tier == "backup"
                    || rf.backup_mode == "external";
                if is_protected {
                    protected_by_storage
                        .entry(rf.storage_id.as_str())
                        .or_default()
                        .push(rf);
                } else {
                    managed_rows.push(rf);
                }
            }

            let has_actionable = managed_rows.len() >= 2;
            let has_protected_internal_dup =
                protected_by_storage.values().any(|v| v.len() >= 2);

            // Intentional cross-tier backups (e.g. 1 managed + 1 backup, or 1 per distinct backup)
            // are NEVER duplicates.
            if !has_actionable && !(include_protected_dups && has_protected_internal_dup) {
                continue;
            }

            // Deterministic advisory keeper selection among managed copies:
            // highest storage priority first (e.g. Hot NVMe > Warm SATA SSD > Archive HDD),
            // then earliest cataloged file_id (preserves original over later ad-hoc copies),
            // then shortest rel_path, then lexicographical rel_path.
            managed_rows.sort_by(|a, b| {
                b.priority
                    .cmp(&a.priority)
                    .then_with(|| a.file_id.cmp(&b.file_id))
                    .then_with(|| a.rel_path.len().cmp(&b.rel_path.len()))
                    .then_with(|| a.rel_path.cmp(&b.rel_path))
            });

            let mut files: Vec<DuplicateFileRow> = Vec::new();
            let mut actionable_redundant: usize = 0;
            let mut protected_redundant: usize = 0;

            if has_actionable {
                for (idx, rf) in managed_rows.iter().enumerate() {
                    let rec = if idx == 0 { "keep" } else { "duplicate" };
                    if idx > 0 {
                        actionable_redundant += 1;
                    }
                    files.push(DuplicateFileRow {
                        file_id: rf.file_id,
                        asset_id: rf.asset_id,
                        storage_id: rf.storage_id.clone(),
                        rel_path: rf.rel_path.clone(),
                        tier: rf.tier.clone(),
                        access_mode: rf.access_mode.clone(),
                        backup_mode: rf.backup_mode.clone(),
                        role: rf.role.clone(),
                        protected: false,
                        recommendation: rec.to_string(),
                    });
                }
            }

            if include_protected_dups && has_protected_internal_dup {
                let mut sids: Vec<&str> = protected_by_storage.keys().copied().collect();
                sids.sort_unstable();
                for sid in sids {
                    let list = &protected_by_storage[sid];
                    if list.len() < 2 {
                        continue;
                    }
                    protected_redundant += list.len() - 1;
                    for rf in list {
                        files.push(DuplicateFileRow {
                            file_id: rf.file_id,
                            asset_id: rf.asset_id,
                            storage_id: rf.storage_id.clone(),
                            rel_path: rf.rel_path.clone(),
                            tier: rf.tier.clone(),
                            access_mode: rf.access_mode.clone(),
                            backup_mode: rf.backup_mode.clone(),
                            role: rf.role.clone(),
                            protected: true,
                            recommendation: "protected".to_string(),
                        });
                    }
                }
            }

            if filter.path_prefix.is_some()
                || filter.path_contains.is_some()
                || compiled_path_regex.is_some()
            {
                let any_match = files.iter().any(|f| {
                    matches_rel_path_filter_with_regex(
                        &f.rel_path,
                        filter.path_prefix.as_deref(),
                        filter.path_contains.as_deref(),
                        compiled_path_regex.as_ref(),
                    )
                });
                if !any_match {
                    continue;
                }
            }

            let meta = &raw_files[0];
            let total_copies = files.len();
            let actionable_copies = if has_actionable { managed_rows.len() } else { 0 };
            let protected_copies = total_copies.saturating_sub(actionable_copies);
            let reclaimable_bytes = meta.byte_size.saturating_mul(actionable_redundant as i64);
            let redundant_bytes = meta
                .byte_size
                .saturating_mul((actionable_redundant + protected_redundant) as i64);

            groups.push(DuplicateGroup {
                content_id,
                hash_algo: meta.hash_algo.clone(),
                hash_hex: meta.hash_hex.clone(),
                format: meta.format.clone(),
                byte_size: meta.byte_size,
                total_copies,
                actionable_copies,
                protected_copies,
                reclaimable_bytes,
                redundant_bytes,
                files,
            });
        }

        groups.sort_by(|a, b| {
            b.reclaimable_bytes
                .cmp(&a.reclaimable_bytes)
                .then_with(|| b.redundant_bytes.cmp(&a.redundant_bytes))
                .then_with(|| b.byte_size.cmp(&a.byte_size))
                .then_with(|| a.content_id.cmp(&b.content_id))
        });

        let total_groups = groups.len();
        let actionable_groups = groups.iter().filter(|g| g.actionable_copies >= 2).count();
        let protected_only_groups = total_groups.saturating_sub(actionable_groups);
        let actionable_redundant_files: usize = groups
            .iter()
            .map(|g| g.actionable_copies.saturating_sub(1))
            .sum();
        let total_redundant_files: usize = groups
            .iter()
            .map(|g| {
                let mut r = g.actionable_copies.saturating_sub(1);
                if g.protected_copies >= 2 {
                    let mut by_s: HashMap<&str, usize> = HashMap::new();
                    for f in &g.files {
                        if f.protected {
                            *by_s.entry(f.storage_id.as_str()).or_insert(0) += 1;
                        }
                    }
                    r += by_s.values().map(|c| c.saturating_sub(1)).sum::<usize>();
                }
                r
            })
            .sum();
        let reclaimable_bytes: i64 = groups.iter().map(|g| g.reclaimable_bytes).sum();
        let total_redundant_bytes: i64 = groups.iter().map(|g| g.redundant_bytes).sum();

        if let Some(limit) = filter.limit {
            if limit > 0 && groups.len() > limit {
                groups.truncate(limit);
            }
        }
        let returned_groups = groups.len();

        Ok(DuplicateReport {
            total_groups,
            returned_groups,
            actionable_groups,
            protected_only_groups,
            total_redundant_files,
            actionable_redundant_files,
            total_redundant_bytes,
            reclaimable_bytes,
            groups,
        })
    }

    pub fn find(&self, filter: &FindFilter) -> DbResult<Vec<FindRow>> {
        Ok(self.find_page(filter)?.items)
    }

    /// Keyset-paginated search over files ordered by
    /// `COALESCE(a.captured_at, '') DESC, f.id ASC`.
    /// Defaults to `f.presence = 'present'` unless `filter.presence` specifies
    /// `missing`, `corrupted`, or `all`.
    /// Uses a keyset cursor and one lookahead row. The fixed index probe
    /// below is independent of the page number.
    pub fn find_page(&self, filter: &FindFilter) -> DbResult<FindPage> {
        // Only trust a dated prefix if it includes the lookahead row.
        if filter.limit.is_some_and(|n| (1..=1000).contains(&n)) {
            let browse = FindFilter {
                limit: filter.limit,
                cursor: filter.cursor.clone(),
                storage_id: filter.storage_id.clone(),
                camera: filter.camera.clone(),
                lens: filter.lens.clone(),
                min_iso: filter.min_iso,
                max_iso: filter.max_iso,
                min_focal_mm: filter.min_focal_mm,
                max_focal_mm: filter.max_focal_mm,
                min_f_number: filter.min_f_number,
                max_f_number: filter.max_f_number,
                role: filter.role.clone(),
                from_date: filter.from_date.clone(),
                to_date: filter.to_date.clone(),
                format: filter.format.clone(),
                presence: filter.presence.clone(),
                ..Default::default()
            };
            if filter == &browse
                && filter.presence.as_deref().is_none_or(|p| p.eq_ignore_ascii_case("present"))
            {
                if filter.cursor.as_ref().is_some_and(|c| c.captured_at.is_empty()) {
                    return self.query_find_page(filter, FindPlan::DateTail(""));
                }
                let page = self.query_find_page(filter, FindPlan::DatedPrefix)?;
                if page.has_more {
                    return Ok(page);
                }
                // A sparse match can exhaust the probe far from the end.
                // Only expand the remaining dates when their range is small.
                if let Some(cursor) = &filter.cursor {
                    let near_end: bool = self.conn.query_row(
                        "SELECT NOT EXISTS (
                            SELECT 1 FROM assets WHERE captured_at > '' AND captured_at <= ?
                            LIMIT 1 OFFSET ?
                         )",
                        rusqlite::params![cursor.captured_at, FIND_PROBE_ASSETS],
                        |row| row.get(0),
                    )?;
                    if near_end {
                        return self.query_find_page(filter, FindPlan::DateTail(&cursor.captured_at));
                    }
                }
                // Numeric and date comparisons reject NULL. A literal gear prefix also
                // excludes unlinked files, whose gear is treated as empty.
                let requires_asset = filter.from_date.is_some()
                    || filter.to_date.is_some()
                    || filter.min_iso.is_some()
                    || filter.max_iso.is_some()
                    || filter.min_focal_mm.is_some()
                    || filter.max_focal_mm.is_some()
                    || filter.min_f_number.is_some()
                    || filter.max_f_number.is_some()
                    || [filter.camera.as_deref(), filter.lens.as_deref()]
                        .into_iter()
                        .flatten()
                        .any(|s| s.starts_with(char::is_alphanumeric));
                if let Some(fmt) = filter.format.as_deref().filter(|s| !s.is_empty()) {
                    // A common format may have hundreds of thousands of copies.
                    // For mixed filters use the covering format index to decide
                    // whether to narrow down assets first. This is a cost hint
                    // only; both plans apply the complete filter.
                    let prefer_assets = requires_asset && self.conn.query_row(
                        "SELECT EXISTS (
                            SELECT 1 FROM contents INDEXED BY idx_contents_format
                            WHERE LOWER(format) = LOWER(?) LIMIT 1 OFFSET ?
                         )",
                        rusqlite::params![fmt, FIND_PROBE_ASSETS],
                        |row| row.get::<_, bool>(0),
                    )?;
                    if !prefer_assets {
                        return self.query_find_page(filter, FindPlan::MatchingContents);
                    }
                }
                if requires_asset {
                    return self.query_find_page(filter, FindPlan::MatchingAssets);
                }
                if filter.role.is_some() && filter.storage_id.is_none() {
                    return self.query_find_page(filter, FindPlan::ScanRoles);
                }
            }
        }
        self.query_find_page(filter, FindPlan::General)
    }

    fn query_find_page(&self, filter: &FindFilter, plan: FindPlan<'_>) -> DbResult<FindPage> {
        let dated_probe = plan == FindPlan::DatedPrefix;
        let projection = "f.id, f.asset_id, a.public_id, f.storage_id, f.rel_path, f.role,
                    COALESCE(c.format, f.ext), f.byte_size,
                    a.captured_at, a.camera_model, a.lens_model,
                    a.focal_length_mm, a.focal_length_35mm, a.f_number, a.shutter_speed_str, a.iso,
                    a.duration_ms, a.fps, f.presence";
        #[cfg(test)]
        let projection = workloads::projection(&self.conn, projection)?;
        #[cfg(test)]
        let projection = projection.as_str();
        let effective_limit = filter.limit.filter(|&l| l > 0);
        // Sort only IDs for a bounded page. Loading full rows (and their Content metadata)
        // before LIMIT causes random reads and wide temporary sort records for the entire catalog.
        let mut bind_values: Vec<rusqlite::types::Value> = Vec::new();
        let content_join = if filter.format.is_some() {
            "LEFT JOIN contents c ON c.id = f.content_id"
        } else {
            ""
        };
        let mut sql = if dated_probe {
            // Drive the join from the date index. Bound work for sparse storages
            // by date, not asset ID, so ties at the cutoff are always complete.
            // Without INDEXED BY, SQLite can scan a storage for every asset.
            // Anchor the probe at the earlier of the cursor and the date
            // ceiling. Otherwise an older interval would miss the entire probe.
            let ceiling = filter.cursor.as_ref().map(|c| &c.captured_at)
                .into_iter()
                .chain(filter.to_date.as_ref())
                .min();
            let upper = if let Some(date) = ceiling {
                bind_values.push(date.clone().into());
                "AND captured_at <= ?1"
            } else {
                ""
            };
            format!(
                "SELECT f.id FROM assets a
                 CROSS JOIN files f INDEXED BY idx_files_asset_id ON f.asset_id = a.id
                 {content_join}
                 WHERE a.captured_at > '' {upper}
                   AND a.captured_at >= COALESCE((
                       SELECT captured_at FROM assets WHERE captured_at > '' {upper}
                       ORDER BY captured_at DESC LIMIT 1 OFFSET {}
                   ), '')",
                FIND_PROBE_ASSETS - 1
            )
        } else if let FindPlan::DateTail(ceiling) = plan {
            // Include the entire cursor timestamp, NULL/empty dates and
            // unlinked files. The shared cursor predicate breaks ties by ID.
            bind_values.push(ceiling.to_owned().into());
            format!(
                "SELECT f.id FROM files f INDEXED BY idx_files_asset_id
                 LEFT JOIN assets a ON a.id = f.asset_id
                 {content_join}
                 WHERE (f.asset_id IS NULL OR f.asset_id IN (
                     SELECT id FROM assets WHERE captured_at IS NULL OR captured_at <= ?
                 ))"
            )
        } else if plan == FindPlan::MatchingAssets {
            format!(
                "SELECT f.id FROM assets a
                 CROSS JOIN files f INDEXED BY idx_files_asset_id ON f.asset_id = a.id
                 {content_join} WHERE 1 = 1"
            )
        } else if plan == FindPlan::MatchingContents {
            "SELECT f.id FROM contents c
             CROSS JOIN files f INDEXED BY idx_files_content_id ON f.content_id = c.id
             LEFT JOIN assets a ON a.id = f.asset_id
             WHERE 1 = 1".to_owned()
        } else {
            // No index covers role. Walking a presence index would fetch
            // nearly every file in random order for a sparse role.
            let scan = if plan == FindPlan::ScanRoles { "NOT INDEXED" } else { "" };
            format!(
                "SELECT {} FROM files f {scan}
                 LEFT JOIN contents c ON c.id = f.content_id
                 LEFT JOIN assets a ON a.id = f.asset_id
                 WHERE 1 = 1",
                if effective_limit.is_some() { "f.id" } else { projection },
            )
        };

        match filter.presence.as_deref().map(|s| s.to_ascii_lowercase()).as_deref() {
            None | Some("present") => {
                sql.push_str(" AND f.presence = 'present'");
            }
            Some("missing") => {
                sql.push_str(" AND f.presence = 'missing'");
            }
            Some("corrupted") => {
                sql.push_str(" AND f.presence = 'corrupted'");
            }
            Some("all") => {}
            Some(other) => {
                return Err(crate::error::DbError::InvalidInput(format!(
                    "invalid presence filter '{other}'; expected one of: present, missing, corrupted, all"
                )));
            }
        }

        if let Some(s) = &filter.storage_id {
            sql.push_str(" AND f.storage_id = ?");
            bind_values.push(s.clone().into());
        }
        if let Some(fmt) = &filter.format {
            sql.push_str(" AND LOWER(COALESCE(c.format, '')) = LOWER(?)");
            bind_values.push(fmt.clone().into());
        }
        if let Some(cam) = &filter.camera {
            sql.push_str(" AND LOWER(COALESCE(a.camera_model, '')) LIKE LOWER(?)");
            bind_values.push(format!("%{cam}%").into());
        }
        if let Some(lens) = &filter.lens {
            sql.push_str(" AND LOWER(COALESCE(a.lens_model, '')) LIKE LOWER(?)");
            bind_values.push(format!("%{lens}%").into());
        }
        if let Some(from) = &filter.from_date {
            sql.push_str(" AND a.captured_at >= ?");
            bind_values.push(from.clone().into());
        }
        if let Some(to) = &filter.to_date {
            sql.push_str(" AND a.captured_at <= ?");
            bind_values.push(to.clone().into());
        }
        if let Some(min_fl) = filter.min_focal_mm {
            sql.push_str(" AND a.focal_length_mm >= ?");
            bind_values.push(min_fl.into());
        }
        if let Some(max_fl) = filter.max_focal_mm {
            sql.push_str(" AND a.focal_length_mm <= ?");
            bind_values.push(max_fl.into());
        }
        if let Some(min_iso) = filter.min_iso {
            sql.push_str(" AND a.iso >= ?");
            bind_values.push(min_iso.into());
        }
        if let Some(max_iso) = filter.max_iso {
            sql.push_str(" AND a.iso <= ?");
            bind_values.push(max_iso.into());
        }
        if let Some(min_f) = filter.min_f_number {
            sql.push_str(" AND a.f_number >= ?");
            bind_values.push(min_f.into());
        }
        if let Some(max_f) = filter.max_f_number {
            sql.push_str(" AND a.f_number <= ?");
            bind_values.push(max_f.into());
        }
        if let Some(raw_prefix) = &filter.path_prefix {
            let norm = normalize_path_prefix(raw_prefix);
            if !norm.is_empty() {
                sql.push_str(
                    " AND (LOWER(f.rel_path) = LOWER(?) OR LOWER(f.rel_path) LIKE LOWER(?) ESCAPE '\\')",
                );
                bind_values.push(norm.clone().into());
                bind_values.push(escape_like_prefix_dir(&norm).into());
            }
        }
        if let Some(path_sub) = &filter.path_contains {
            sql.push_str(" AND LOWER(f.rel_path) LIKE LOWER(?) ESCAPE '\\'");
            bind_values.push(escape_like_contains(path_sub).into());
        }
        if let Some(pat) = &filter.path_regex {
            let _ = compile_path_regex(pat)?;
            sql.push_str(" AND f.rel_path REGEXP ?");
            bind_values.push(pat.trim().to_string().into());
        }
        if let Some(aid) = filter.asset_id {
            sql.push_str(" AND f.asset_id = ?");
            bind_values.push(aid.into());
        }
        if let Some(fid) = filter.file_id {
            sql.push_str(" AND f.id = ?");
            bind_values.push(fid.into());
        }
        if let Some(role) = &filter.role {
            sql.push_str(" AND LOWER(f.role) = LOWER(?)");
            bind_values.push(role.clone().into());
        }
        if filter.unbacked_only {
            sql.push_str(
                " AND f.content_id IS NOT NULL
                  AND NOT EXISTS (
                      SELECT 1 FROM files fb
                      JOIN storages sb ON sb.id = fb.storage_id
                      WHERE fb.content_id = f.content_id
                        AND fb.presence = 'present'
                        AND sb.tier = 'backup'
                  )",
            );
        }
        for st in &filter.on_storages {
            let trimmed = st.trim();
            if !trimmed.is_empty() {
                // Check once for an empty storage before probing each content.
                let param = bind_values.len() + 1;
                sql.push_str(&format!(
                    " AND EXISTS (
                          SELECT 1 FROM files WHERE storage_id = ?{param} AND presence = 'present'
                      )
                      AND f.content_id IS NOT NULL
                      AND EXISTS (
                          SELECT 1 FROM files fon
                          WHERE fon.presence = 'present'
                            AND fon.content_id = f.content_id
                            AND fon.storage_id = ?{param}
                      )",
                ));
                bind_values.push(trimmed.to_string().into());
            }
        }
        for st in &filter.not_on_storages {
            let trimmed = st.trim();
            if !trimmed.is_empty() {
                sql.push_str(
                    " AND f.content_id IS NOT NULL
                      AND NOT EXISTS (
                          SELECT 1 FROM files fno
                          WHERE fno.presence = 'present'
                            AND fno.content_id = f.content_id
                            AND fno.storage_id = ?
                      )",
                );
                bind_values.push(trimmed.to_string().into());
            }
        }
        if let Some(ts) = &filter.added_since {
            sql.push_str(" AND f.created_at >= ?");
            bind_values.push(ts.clone().into());
        }
        if let Some(ts) = &filter.updated_since {
            sql.push_str(" AND f.updated_at >= ?");
            bind_values.push(ts.clone().into());
        }
        if let Some(cursor) = &filter.cursor {
            sql.push_str(
                " AND (COALESCE(a.captured_at, '') < ? OR (COALESCE(a.captured_at, '') = ? AND f.id > ?))",
            );
            bind_values.push(cursor.captured_at.clone().into());
            bind_values.push(cursor.captured_at.clone().into());
            bind_values.push(cursor.file_id.into());
        }

        let order_by = if filter.cursor.is_none() && filter.added_since.is_some() {
            " ORDER BY f.created_at DESC, f.id DESC"
        } else if filter.cursor.is_none() && filter.updated_since.is_some() {
            " ORDER BY f.updated_at DESC, f.id DESC"
        } else {
            " ORDER BY COALESCE(a.captured_at, '') DESC, f.id ASC"
        };
        if dated_probe {
            sql.push_str(" ORDER BY a.captured_at DESC, f.id ASC");
        } else {
            sql.push_str(order_by);
        }

        if let Some(limit) = effective_limit {
            sql.push_str(" LIMIT ?");
            bind_values.push(limit.saturating_add(1).into());
            // The outer ORDER BY is necessary: a materialized CTE does not guarantee output order.
            sql = format!(
                "WITH selected AS MATERIALIZED ({sql})
                 SELECT {projection} FROM selected
                 JOIN files f ON f.id = selected.id
                 LEFT JOIN contents c ON c.id = f.content_id
                 LEFT JOIN assets a ON a.id = f.asset_id{order_by}"
            );
        }

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(bind_values), |r| {
            Ok(FindRow {
                file_id: r.get(0)?,
                asset_id: r.get(1)?,
                asset_public_id: r.get(2)?,
                storage_id: r.get(3)?,
                rel_path: r.get(4)?,
                full_path: None,
                role: r.get(5)?,
                presence: r.get(18)?,
                format: r.get(6)?,
                byte_size: r.get(7)?,
                captured_at: r.get(8)?,
                camera_model: r.get(9)?,
                lens_model: r.get(10)?,
                focal_length_mm: r.get(11)?,
                focal_length_35mm: r.get(12)?,
                f_number: r.get(13)?,
                shutter_speed_str: r.get(14)?,
                iso: r.get(15)?,
                duration_ms: r.get(16)?,
                fps: r.get(17)?,
            })
        })?;

        let mut items = Vec::new();
        for row in rows {
            items.push(row?);
        }

        let has_more = match effective_limit {
            Some(limit) if (items.len() as i64) > limit => {
                items.truncate(limit as usize);
                true
            }
            _ => false,
        };

        let next_cursor = if has_more {
            items.last().map(|last| {
                FindCursor {
                    captured_at: last.captured_at.clone().unwrap_or_default(),
                    file_id: last.file_id,
                }
                .encode()
            })
        } else {
            None
        };

        Ok(FindPage {
            items,
            has_more,
            next_cursor,
        })
    }

    /// Resolve catalog file rows targeted by `wingpv delete` (`--file-id`, `--asset-id`, or `--storage`+`--path`).
    pub fn resolve_delete_candidates(
        &self,
        file_ids: &[i64],
        asset_ids: &[i64],
        storage_and_path: Option<(&str, &str)>,
        storage_filter: Option<&str>,
    ) -> DbResult<Vec<DeleteCandidateRow>> {
        let mut out: Vec<DeleteCandidateRow> = Vec::new();
        let mut seen: HashSet<i64> = HashSet::new();

        let base_select = "SELECT f.id, f.asset_id, f.content_id, f.storage_id, f.rel_path,
                                  f.role, f.presence, f.byte_size, c.hash_algo, c.hash_hex,
                                  CASE
                                      WHEN f.content_id IS NULL THEN 1
                                      ELSE (SELECT COUNT(*) FROM files fc WHERE fc.content_id = f.content_id AND fc.presence = 'present')
                                  END AS total_copies
                           FROM files f
                           LEFT JOIN contents c ON c.id = f.content_id";

        let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<DeleteCandidateRow> {
            Ok(DeleteCandidateRow {
                file_id: r.get(0)?,
                asset_id: r.get(1)?,
                content_id: r.get(2)?,
                storage_id: r.get(3)?,
                rel_path: r.get(4)?,
                role: r.get(5)?,
                presence: r.get(6)?,
                byte_size: r.get(7)?,
                hash_algo: r.get(8)?,
                hash_hex: r.get(9)?,
                total_present_copies_of_content: r.get(10)?,
            })
        };

        for &fid in file_ids {
            let sql = format!("{base_select} WHERE f.id = ?1");
            if let Some(row) = self.conn.query_row(&sql, params![fid], map_row).optional()? {
                if seen.insert(row.file_id) {
                    out.push(row);
                }
            }
        }

        for &aid in asset_ids {
            let mut sql = format!("{base_select} WHERE f.asset_id = ?1 AND f.presence = 'present'");
            let mut binds: Vec<rusqlite::types::Value> = vec![aid.into()];
            if let Some(st) = storage_filter {
                sql.push_str(" AND f.storage_id = ?2");
                binds.push(st.to_string().into());
            }
            sql.push_str(" ORDER BY f.storage_id ASC, f.rel_path ASC");
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(binds), map_row)?;
            for row in rows {
                let r = row?;
                if seen.insert(r.file_id) {
                    out.push(r);
                }
            }
        }

        if let Some((st, rel)) = storage_and_path {
            let norm_rel = rel.replace('\\', "/");
            let sql = format!(
                "{base_select} WHERE f.storage_id = ?1 AND (f.rel_path = ?2 OR LOWER(f.rel_path) = LOWER(?2))"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(params![st, norm_rel], map_row)?;
            for row in rows {
                let r = row?;
                if seen.insert(r.file_id) {
                    out.push(r);
                }
            }
        }

        out.sort_by(|a, b| {
            a.storage_id
                .cmp(&b.storage_id)
                .then_with(|| a.rel_path.cmp(&b.rel_path))
                .then_with(|| a.file_id.cmp(&b.file_id))
        });
        Ok(out)
    }

    /// Atomically remove a deleted file from `files` (or mark `missing` if referenced by `quarantine_records`),
    /// clean up orphaned `assets`/`contents`, commit its `operation_journal` row, and bump `catalog_generation`.
    pub fn commit_deleted_file(&mut self, file_id: i64, journal_id: i64) -> DbResult<(u64, u64)> {
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;

        // Preserve journal audit rows before removing the `files` row
        tx.execute(
            "UPDATE operation_journal SET file_id = NULL WHERE file_id = ?1",
            params![file_id],
        )?;

        let has_quarantine_ref: bool = tx
            .query_row(
                "SELECT 1 FROM quarantine_records WHERE file_id = ?1 LIMIT 1",
                params![file_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();

        if has_quarantine_ref {
            tx.execute(
                "UPDATE files SET presence = 'missing', updated_at = ?1 WHERE id = ?2",
                params![now, file_id],
            )?;
        } else {
            tx.execute("DELETE FROM files WHERE id = ?1", params![file_id])?;
        }

        // Preserve audit history in operation_journal before deleting orphaned assets
        tx.execute(
            "UPDATE operation_journal
             SET asset_id = NULL
             WHERE asset_id IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM files WHERE files.asset_id = operation_journal.asset_id)
               AND NOT EXISTS (SELECT 1 FROM quarantine_records WHERE quarantine_records.asset_id = operation_journal.asset_id)",
            [],
        )?;

        let deleted_orphan_assets = tx.execute(
            "DELETE FROM assets
             WHERE NOT EXISTS (SELECT 1 FROM files WHERE files.asset_id = assets.id)
               AND NOT EXISTS (SELECT 1 FROM quarantine_records WHERE quarantine_records.asset_id = assets.id)",
            [],
        )? as u64;

        let deleted_orphan_contents = tx.execute(
            "DELETE FROM contents
             WHERE NOT EXISTS (SELECT 1 FROM files WHERE files.content_id = contents.id)
               AND NOT EXISTS (SELECT 1 FROM quarantine_records WHERE quarantine_records.content_id = contents.id)",
            [],
        )? as u64;

        tx.execute(
            "UPDATE operation_journal SET state = 'committed', updated_at = ?1 WHERE id = ?2",
            params![now, journal_id],
        )?;

        bump_catalog_generation_conn(&tx)?;
        tx.commit()?;
        Ok((deleted_orphan_assets, deleted_orphan_contents))
    }

    /// Select present files on `src_storage_id` eligible for tier migration (`wingpv move`),
    /// annotated with backup presence and `hot_pinned` status.
    pub fn select_move_candidates(
        &self,
        src_storage_id: &str,
        path_prefix: Option<&str>,
        year: Option<&str>,
    ) -> DbResult<Vec<MoveCandidateRow>> {
        self.select_move_candidates_range(src_storage_id, path_prefix, year, None, None)
    }

    /// Select candidate files for tier migration with optional path prefix, 4-digit year,
    /// and/or capture date range (`from_date` / `to_date`).
    pub fn select_move_candidates_range(
        &self,
        src_storage_id: &str,
        path_prefix: Option<&str>,
        year: Option<&str>,
        from_date: Option<&str>,
        to_date: Option<&str>,
    ) -> DbResult<Vec<MoveCandidateRow>> {
        let mut sql = String::from(
            "SELECT f.id, f.asset_id, f.content_id, f.storage_id, f.rel_path, f.role, f.byte_size,
                    COALESCE(c.hash_algo, 'blake3'), c.hash_hex,
                    CASE
                        WHEN f.content_id IS NULL THEN 0
                        WHEN EXISTS (
                            SELECT 1
                            FROM files fb
                            JOIN storages sb ON sb.id = fb.storage_id
                            WHERE fb.content_id = f.content_id
                              AND fb.presence = 'present'
                              AND sb.tier = 'backup'
                        ) THEN 1
                        ELSE 0
                    END AS is_backed_up,
                    COALESCE(a.hot_pinned, 0) AS is_hot_pinned,
                    a.captured_at
             FROM files f
             LEFT JOIN contents c ON c.id = f.content_id
             LEFT JOIN assets a ON a.id = f.asset_id
             WHERE f.storage_id = ?1
               AND f.presence = 'present'
               AND f.role NOT IN ('quarantined', 'trashed', 'deleted')",
        );
        let mut binds: Vec<rusqlite::types::Value> = vec![src_storage_id.to_string().into()];

        if let Some(prefix) = path_prefix.map(str::trim).filter(|s| !s.is_empty()) {
            let norm = prefix.replace('\\', "/").trim_matches('/').to_string();
            if !norm.is_empty() {
                sql.push_str(" AND (LOWER(f.rel_path) = LOWER(?) OR LOWER(f.rel_path) LIKE LOWER(?) ESCAPE '\\')");
                let mut escaped = String::with_capacity(norm.len() + 2);
                for ch in norm.chars() {
                    if matches!(ch, '\\' | '%' | '_') {
                        escaped.push('\\');
                    }
                    escaped.push(ch);
                }
                escaped.push_str("/%");
                binds.push(norm.into());
                binds.push(escaped.into());
            }
        }

        if let Some(y) = year.map(str::trim).filter(|s| !s.is_empty()) {
            sql.push_str(" AND substr(a.captured_at, 1, 4) = ?");
            binds.push(y.to_string().into());
        }
        if let Some(from) = from_date.map(str::trim).filter(|s| !s.is_empty()) {
            sql.push_str(" AND a.captured_at >= ?");
            binds.push(from.to_string().into());
        }
        if let Some(to) = to_date.map(str::trim).filter(|s| !s.is_empty()) {
            sql.push_str(" AND a.captured_at <= ?");
            binds.push(to.to_string().into());
        }

        sql.push_str(" ORDER BY COALESCE(a.captured_at, '9999') ASC, f.rel_path ASC, f.id ASC");

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(binds), |r| {
            let rel_path: String = r.get(4)?;
            let folder = extract_event_folder(&rel_path);
            Ok(MoveCandidateRow {
                file_id: r.get(0)?,
                asset_id: r.get(1)?,
                content_id: r.get(2)?,
                storage_id: r.get(3)?,
                rel_path,
                folder,
                role: r.get(5)?,
                byte_size: r.get(6)?,
                hash_algo: r.get(7)?,
                hash_hex: r.get(8)?,
                is_backed_up: r.get::<_, i64>(9)? != 0,
                is_hot_pinned: r.get::<_, i64>(10)? != 0,
                captured_at: r.get(11)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// List all present backup-tier file copies for a given `content_id`.
    /// Used by Fail-Closed archive eviction to physically verify at least one live,
    /// volume-matched, hash-identical backup copy before removing a local archive copy.
    pub fn list_backup_copies_for_content(
        &self,
        content_id: i64,
    ) -> DbResult<Vec<BackupCopyLocation>> {
        let mut stmt = self.conn.prepare(
            "SELECT f.id, f.storage_id, f.rel_path, f.byte_size
             FROM files f
             JOIN storages s ON s.id = f.storage_id
             WHERE f.content_id = ?1
               AND f.presence = 'present'
               AND f.role NOT IN ('quarantined', 'trashed', 'deleted')
               AND s.tier = 'backup'
             ORDER BY f.storage_id ASC, f.id ASC",
        )?;
        let rows = stmt.query_map(params![content_id], |r| {
            Ok(BackupCopyLocation {
                file_id: r.get(0)?,
                storage_id: r.get(1)?,
                rel_path: r.get(2)?,
                byte_size: r.get(3)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Set or clear `assets.hot_pinned` for the given Asset IDs (prevents eviction off Hot tier).
    pub fn set_asset_hot_pinned(&mut self, asset_ids: &[i64], pinned: bool) -> DbResult<u64> {
        if asset_ids.is_empty() {
            return Ok(0);
        }
        let now = Utc::now().to_rfc3339();
        let val = if pinned { 1i64 } else { 0i64 };
        let tx = self.conn.transaction()?;
        let mut updated = 0u64;
        {
            let mut stmt = tx.prepare_cached(
                "UPDATE assets SET hot_pinned = ?1, updated_at = ?2 WHERE id = ?3",
            )?;
            for &aid in asset_ids {
                updated += stmt.execute(params![val, now, aid])? as u64;
            }
        }
        tx.commit()?;
        Ok(updated)
    }

    /// Atomically commit a verified tier move (`files.storage_id` + `rel_path`) while preserving
    /// `file_id`, `asset_id`, ratings, tags, and `hot_pinned`. If an identical row already exists
    /// at `(dst_storage_id, dst_rel_path)`, deduplicates cleanly instead of violating UNIQUE constraint.
    pub fn commit_moved_file(
        &mut self,
        file_id: i64,
        dst_storage_id: &str,
        dst_rel_path: &str,
        journal_id: i64,
    ) -> DbResult<()> {
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;

        let existing_dst_id: Option<i64> = tx
            .query_row(
                "SELECT id FROM files WHERE storage_id = ?1 AND rel_path = ?2 AND id != ?3",
                params![dst_storage_id, dst_rel_path, file_id],
                |r| r.get(0),
            )
            .optional()?;

        if let Some(dst_fid) = existing_dst_id {
            // Destination row already exists (e.g. SkippedIdentical): refresh dst row and retire src row
            tx.execute(
                "UPDATE files
                 SET presence = 'present', last_seen_at = ?1, last_verified_at = ?1, updated_at = ?1
                 WHERE id = ?2",
                params![now, dst_fid],
            )?;
            tx.execute(
                "UPDATE operation_journal SET file_id = ?1 WHERE file_id = ?2",
                params![dst_fid, file_id],
            )?;
            let has_quarantine_ref: bool = tx
                .query_row(
                    "SELECT 1 FROM quarantine_records WHERE file_id = ?1 LIMIT 1",
                    params![file_id],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if has_quarantine_ref {
                tx.execute(
                    "UPDATE files SET presence = 'missing', updated_at = ?1 WHERE id = ?2",
                    params![now, file_id],
                )?;
            } else {
                tx.execute("DELETE FROM files WHERE id = ?1", params![file_id])?;
            }
        } else {
            tx.execute(
                "UPDATE files
                 SET storage_id = ?1,
                     rel_path = ?2,
                     presence = 'present',
                     last_seen_at = ?3,
                     last_verified_at = ?3,
                     updated_at = ?3
                 WHERE id = ?4",
                params![dst_storage_id, dst_rel_path, now, file_id],
            )?;
        }

        tx.execute(
            "UPDATE operation_journal SET state = 'committed', updated_at = ?1 WHERE id = ?2",
            params![now, journal_id],
        )?;
        bump_catalog_generation_conn(&tx)?;
        tx.commit()?;
        Ok(())
    }

    /// Safely prune DB records for files whose `presence = 'missing'` and remove any resulting
    /// orphaned `assets` / `contents` rows.
    ///
    /// Safety invariants:
    /// - Never touches physical files on disk.
    /// - Never deletes `present` or `corrupted` file rows.
    /// - Skips any row referenced by `quarantine_records` so quarantine restore stays lossless.
    /// - When `dry_run` is `true`, performs read-only `SELECT`s only (safe on read-only DB handles).
    pub fn prune_missing(
        &mut self,
        filter: &PruneMissingFilter,
        dry_run: bool,
    ) -> DbResult<PruneMissingReport> {
        let mut where_clause = String::from("WHERE f.presence = 'missing'");
        let mut bind_values: Vec<rusqlite::types::Value> = Vec::new();

        if let Some(s) = &filter.storage_id {
            where_clause.push_str(" AND f.storage_id = ?");
            bind_values.push(s.clone().into());
        }
        if let Some(raw_prefix) = &filter.path_prefix {
            let norm = normalize_path_prefix(raw_prefix);
            if !norm.is_empty() {
                where_clause.push_str(
                    " AND (LOWER(f.rel_path) = LOWER(?) OR LOWER(f.rel_path) LIKE LOWER(?) ESCAPE '\\')",
                );
                bind_values.push(norm.clone().into());
                bind_values.push(escape_like_prefix_dir(&norm).into());
            }
        }
        if let Some(p) = &filter.path_contains {
            where_clause.push_str(" AND LOWER(f.rel_path) LIKE LOWER(?) ESCAPE '\\'");
            bind_values.push(escape_like_contains(p).into());
        }
        if let Some(pat) = &filter.path_regex {
            let _ = compile_path_regex(pat)?;
            where_clause.push_str(" AND f.rel_path REGEXP ?");
            bind_values.push(pat.trim().to_string().into());
        }

        let skipped_sql = format!(
            "SELECT COUNT(*) FROM files f {where_clause}
             AND (
                EXISTS (SELECT 1 FROM quarantine_records q WHERE q.file_id = f.id)
                OR EXISTS (SELECT 1 FROM trash_records t WHERE t.status = 'trashed' AND t.file_id = f.id)
             )"
        );
        let skipped_quarantined: i64 = self.conn.query_row(
            &skipped_sql,
            rusqlite::params_from_iter(bind_values.clone()),
            |r| r.get(0),
        )?;

        let select_sql = format!(
            "SELECT f.id, f.storage_id, f.rel_path
             FROM files f {where_clause}
             AND NOT EXISTS (SELECT 1 FROM quarantine_records q WHERE q.file_id = f.id)
             AND NOT EXISTS (SELECT 1 FROM trash_records t WHERE t.status = 'trashed' AND t.file_id = f.id)
             ORDER BY f.storage_id ASC, f.rel_path ASC"
        );
        let delete_cap = filter.max_delete.filter(|&n| n > 0).unwrap_or(usize::MAX);
        let sample_cap = filter
            .sample_limit
            .unwrap_or(usize::MAX)
            .min(delete_cap);
        let mut matched_files: u64 = 0;
        let mut eligible_ids: Vec<i64> = Vec::new();
        let mut sample_paths: Vec<String> = Vec::new();
        {
            let mut stmt = self.conn.prepare(&select_sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(bind_values), |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
            })?;
            for row in rows {
                let (file_id, storage_id, rel_path) = row?;
                matched_files += 1;
                if eligible_ids.len() < delete_cap {
                    eligible_ids.push(file_id);
                }
                if sample_paths.len() < sample_cap {
                    let trimmed = rel_path.replace('\\', "/");
                    let clean = trimmed.trim_start_matches('/');
                    sample_paths.push(format!("{storage_id}:/{clean}"));
                }
            }
        }

        if dry_run || eligible_ids.is_empty() {
            return Ok(PruneMissingReport {
                dry_run,
                matched_files,
                skipped_quarantined: skipped_quarantined.max(0) as u64,
                deleted_files: 0,
                deleted_orphan_assets: 0,
                deleted_orphan_contents: 0,
                sample_paths,
            });
        }

        let tx = self.conn.transaction()?;
        let mut deleted_files: u64 = 0;
        {
            let mut detach_journal_file =
                tx.prepare("UPDATE operation_journal SET file_id = NULL WHERE file_id = ?1")?;
            let mut delete_file =
                tx.prepare("DELETE FROM files WHERE id = ?1 AND presence = 'missing'")?;
            for file_id in &eligible_ids {
                detach_journal_file.execute(params![file_id])?;
                let changed = delete_file.execute(params![file_id])?;
                deleted_files += changed as u64;
            }
        }

        // Preserve audit history in operation_journal before deleting orphaned assets.
        tx.execute(
            "UPDATE operation_journal
             SET asset_id = NULL
             WHERE asset_id IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM files WHERE files.asset_id = operation_journal.asset_id)
               AND NOT EXISTS (SELECT 1 FROM quarantine_records WHERE quarantine_records.asset_id = operation_journal.asset_id)
               AND NOT EXISTS (SELECT 1 FROM trash_records WHERE trash_records.status = 'trashed' AND trash_records.asset_id = operation_journal.asset_id)",
            [],
        )?;

        let deleted_orphan_assets = tx.execute(
            "DELETE FROM assets
             WHERE NOT EXISTS (SELECT 1 FROM files WHERE files.asset_id = assets.id)
               AND NOT EXISTS (SELECT 1 FROM quarantine_records WHERE quarantine_records.asset_id = assets.id)
               AND NOT EXISTS (SELECT 1 FROM trash_records WHERE trash_records.status = 'trashed' AND trash_records.asset_id = assets.id)",
            [],
        )? as u64;

        let deleted_orphan_contents = tx.execute(
            "DELETE FROM contents
             WHERE NOT EXISTS (SELECT 1 FROM files WHERE files.content_id = contents.id)
               AND NOT EXISTS (SELECT 1 FROM quarantine_records WHERE quarantine_records.content_id = contents.id)
               AND NOT EXISTS (SELECT 1 FROM trash_records WHERE trash_records.status = 'trashed' AND trash_records.content_id = contents.id)",
            [],
        )? as u64;

        if deleted_files > 0 {
            bump_catalog_generation_conn(&tx)?;
        }
        tx.commit()?;

        Ok(PruneMissingReport {
            dry_run: false,
            matched_files,
            skipped_quarantined: skipped_quarantined.max(0) as u64,
            deleted_files,
            deleted_orphan_assets,
            deleted_orphan_contents,
            sample_paths,
        })
    }

    /// Resolve concrete present file copies (with content hashes) for a set of matched `FindRow`s.
    /// When `with_companions` is `true`, also expands each matched `asset_id` to include paired
    /// RAW/JPEG files and linked `.xmp`/`.thm` sidecars across all storages.
    pub fn resolve_copy_candidates(
        &self,
        matched_rows: &[FindRow],
        with_companions: bool,
    ) -> DbResult<Vec<CopyCandidateRow>> {
        if matched_rows.is_empty() {
            return Ok(Vec::new());
        }

        let mut seen_file_ids: HashSet<i64> = HashSet::new();
        let mut results: Vec<CopyCandidateRow> = Vec::new();

        let mut query_by_file_id = self.conn.prepare(
            "SELECT f.id, f.asset_id, f.content_id, f.storage_id, s.tier,
                    f.rel_path, f.role, COALESCE(c.format, f.ext), f.byte_size,
                    COALESCE(c.hash_algo, 'blake3'), c.hash_hex
             FROM files f
             JOIN storages s ON s.id = f.storage_id
             LEFT JOIN contents c ON c.id = f.content_id
             WHERE f.id = ?1 AND f.presence = 'present'",
        )?;
        let mut query_by_asset_id = self.conn.prepare(
            "SELECT f.id, f.asset_id, f.content_id, f.storage_id, s.tier,
                    f.rel_path, f.role, COALESCE(c.format, f.ext), f.byte_size,
                    COALESCE(c.hash_algo, 'blake3'), c.hash_hex
             FROM files f
             JOIN storages s ON s.id = f.storage_id
             LEFT JOIN contents c ON c.id = f.content_id
             WHERE f.asset_id = ?1 AND f.presence = 'present'
             ORDER BY s.priority DESC,
                      CASE s.tier WHEN 'hot' THEN 0 WHEN 'warm' THEN 1 WHEN 'archive' THEN 2 WHEN 'inbox' THEN 3 WHEN 'backup' THEN 4 ELSE 5 END,
                      f.id ASC",
        )?;

        let mut seen_assets: HashSet<i64> = HashSet::new();
        for row in matched_rows {
            if with_companions {
                if let Some(aid) = row.asset_id {
                    if seen_assets.insert(aid) {
                        let mapped = query_by_asset_id.query_map(params![aid], |r| {
                            Ok(CopyCandidateRow {
                                file_id: r.get(0)?,
                                asset_id: r.get(1)?,
                                content_id: r.get(2)?,
                                storage_id: r.get(3)?,
                                storage_tier: r.get(4)?,
                                rel_path: r.get(5)?,
                                role: r.get(6)?,
                                format: r.get(7)?,
                                byte_size: r.get(8)?,
                                hash_algo: r.get(9)?,
                                hash_hex: r.get(10)?,
                            })
                        })?;
                        for item in mapped {
                            let c = item?;
                            if seen_file_ids.insert(c.file_id) {
                                results.push(c);
                            }
                        }
                    }
                    continue;
                }
            }

            if seen_file_ids.insert(row.file_id) {
                if let Some(c) = query_by_file_id
                    .query_row(params![row.file_id], |r| {
                        Ok(CopyCandidateRow {
                            file_id: r.get(0)?,
                            asset_id: r.get(1)?,
                            content_id: r.get(2)?,
                            storage_id: r.get(3)?,
                            storage_tier: r.get(4)?,
                            rel_path: r.get(5)?,
                            role: r.get(6)?,
                            format: r.get(7)?,
                            byte_size: r.get(8)?,
                            hash_algo: r.get(9)?,
                            hash_hex: r.get(10)?,
                        })
                    })
                    .optional()?
                {
                    results.push(c);
                }
            }
        }

        Ok(results)
    }

    /// Re-apply `[exif.lens_aliases]` to existing `assets` and `content_metadata` rows
    /// using each row's original `lens_model_raw`, without rescanning files.
    ///
    /// - Idempotent and reversible: removing an alias reverts `lens_model` back to trimmed `lens_model_raw`.
    /// - Preserves `lens_model_raw`, Asset IDs, ratings, tags, and physical files.
    /// - When `dry_run` is `true`, performs read-only aggregation and never mutates the DB.
    pub fn reapply_lens_aliases(
        &mut self,
        aliases: &HashMap<String, String>,
        dry_run: bool,
    ) -> DbResult<NormalizeLensesReport> {
        #[derive(PartialEq, Eq, PartialOrd, Ord)]
        struct ChangeKey {
            raw: String,
            previous: Option<String>,
            normalized: Option<String>,
        }

        let mut change_buckets: BTreeMap<ChangeKey, (u64, u64)> = BTreeMap::new();
        let mut asset_updates: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut content_updates: BTreeMap<String, Option<String>> = BTreeMap::new();

        {
            let mut stmt = self.conn.prepare(
                "SELECT lens_model_raw, lens_model, COUNT(*)
                 FROM assets
                 WHERE lens_model_raw IS NOT NULL
                 GROUP BY lens_model_raw, lens_model",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?;
            for row in rows {
                let (raw, current, cnt) = row?;
                let expected = resolve_lens_alias(&raw, aliases);
                if current != expected {
                    asset_updates.insert(raw.clone(), expected.clone());
                    let key = ChangeKey {
                        raw,
                        previous: current,
                        normalized: expected,
                    };
                    let entry = change_buckets.entry(key).or_insert((0, 0));
                    entry.0 += cnt.max(0) as u64;
                }
            }
        }

        {
            let mut stmt = self.conn.prepare(
                "SELECT lens_model_raw, lens_model, COUNT(*)
                 FROM content_metadata
                 WHERE lens_model_raw IS NOT NULL
                 GROUP BY lens_model_raw, lens_model",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?;
            for row in rows {
                let (raw, current, cnt) = row?;
                let expected = resolve_lens_alias(&raw, aliases);
                if current != expected {
                    content_updates.insert(raw.clone(), expected.clone());
                    let key = ChangeKey {
                        raw,
                        previous: current,
                        normalized: expected,
                    };
                    let entry = change_buckets.entry(key).or_insert((0, 0));
                    entry.1 += cnt.max(0) as u64;
                }
            }
        }

        let mut changes: Vec<LensAliasChange> = change_buckets
            .into_iter()
            .map(|(key, (assets_affected, contents_affected))| LensAliasChange {
                raw_lens: key.raw,
                previous_lens: key.previous,
                normalized_lens: key.normalized,
                assets_affected,
                contents_affected,
            })
            .collect();
        changes.sort_by(|a, b| {
            b.assets_affected
                .cmp(&a.assets_affected)
                .then_with(|| b.contents_affected.cmp(&a.contents_affected))
                .then_with(|| a.raw_lens.cmp(&b.raw_lens))
        });

        let (assets_updated, contents_updated) = if dry_run {
            let a_total = changes.iter().map(|c| c.assets_affected).sum();
            let c_total = changes.iter().map(|c| c.contents_affected).sum();
            (a_total, c_total)
        } else if asset_updates.is_empty() && content_updates.is_empty() {
            (0, 0)
        } else {
            let now = Utc::now().to_rfc3339();
            let tx = self.conn.transaction()?;
            let mut a_total = 0u64;
            let mut c_total = 0u64;

            if !asset_updates.is_empty() {
                let mut stmt = tx.prepare_cached(
                    "UPDATE assets
                     SET lens_model = ?1, updated_at = ?2
                     WHERE lens_model_raw = ?3 AND lens_model IS NOT ?1",
                )?;
                for (raw, expected) in &asset_updates {
                    let n = stmt.execute(params![expected.as_deref(), now, raw])?;
                    a_total += n as u64;
                }
            }

            if !content_updates.is_empty() {
                let mut stmt = tx.prepare_cached(
                    "UPDATE content_metadata
                     SET lens_model = ?1
                     WHERE lens_model_raw = ?2 AND lens_model IS NOT ?1",
                )?;
                for (raw, expected) in &content_updates {
                    let n = stmt.execute(params![expected.as_deref(), raw])?;
                    c_total += n as u64;
                }
            }

            if a_total + c_total > 0 {
                advance_summaries(&tx, SummaryChange::Metadata)?;
            }
            tx.commit()?;
            (a_total, c_total)
        };

        Ok(NormalizeLensesReport {
            dry_run,
            aliases_configured: aliases.len(),
            assets_updated,
            contents_updated,
            changes,
        })
    }

    /// Populate a fresh temporary benchmark database with `target_files` realistic synthetic
    /// RAW+JPEG records across two storages (Hot NVMe + External Backup NAS) using standard
    /// durable WAL batch transactions (never mutates real photo assets).
    pub fn seed_synthetic_benchmark(&mut self, target_files: usize) -> DbResult<SeedBenchmarkReport> {
        use std::path::PathBuf;
        use wing_photovault_core::model::{AccessMode, BackupMode, MediaType, StorageTier};

        if target_files == 0 {
            return Ok(SeedBenchmarkReport::default());
        }

        self.upsert_host("bench-host", "Benchmark Host", "synthetic")?;
        let hot = StorageConfig {
            id: "ssd_hot_bench".into(),
            root: PathBuf::from("/bench/hot"),
            media: MediaType::Nvme,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("bench-nvme".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        let nas = StorageConfig {
            id: "nas_backup_bench".into(),
            root: PathBuf::from("/bench/nas"),
            media: MediaType::Hdd,
            tier: StorageTier::Backup,
            access_mode: AccessMode::ReadOnly,
            backup_mode: BackupMode::External,
            failure_domain: Some("bench-nas".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        self.upsert_storage(&hot, "bench-host", StorageStatus::Online)?;
        self.upsert_storage(&nas, "bench-host", StorageStatus::Online)?;
        let run_hot = self.start_scan_run(&hot.id, "benchmark-seed")?;
        let run_nas = self.start_scan_run(&nas.id, "benchmark-seed")?;

        const CAMERAS: [&str; 8] = [
            "Canon EOS R5m2",
            "Canon EOS 7D Mark II",
            "Canon EOS R5",
            "Canon EOS 90D",
            "Canon EOS R7",
            "Canon EOS 6D Mark II",
            "Canon EOS 10D",
            "Canon EOS 20D",
        ];
        const LENSES: [&str; 8] = [
            "RF100-500mm F4.5-7.1 L IS USM",
            "EF100-400mm f/4.5-5.6L IS II USM",
            "RF200-800mm F6.3-9 IS USM",
            "EF24-105mm f/4L IS USM",
            "Unknown 100-400mm",
            "60-600mm F4.5-6.3 DG OS HSM | Sports 018",
            "Unknown 28-75mm",
            "RF24-105mm F4 L IS USM",
        ];

        let now = Utc::now().to_rfc3339();
        let batch_assets = 5_000usize;
        let total_assets = target_files.div_ceil(2);
        let mut files_created = 0u64;
        let mut assets_created = 0u64;
        let mut contents_created = 0u64;

        let mut asset_idx = 0usize;
        while asset_idx < total_assets {
            let chunk_end = (asset_idx + batch_assets).min(total_assets);
            let tx = self.conn.transaction()?;
            {
                let mut ins_asset = tx.prepare_cached(
                    "INSERT INTO assets (
                        public_id, captured_at, camera_make, camera_model,
                        lens_model_raw, lens_model, focal_length_mm, f_number,
                        shutter_speed_s, shutter_speed_str, iso, created_at, updated_at
                     ) VALUES (?1, ?2, 'Canon', ?3, ?4, ?4, ?5, 5.6, 0.0005, '1/2000', ?6, ?7, ?7)",
                )?;
                let mut ins_content = tx.prepare_cached(
                    "INSERT INTO contents (
                        hash_algo, hash_hex, byte_size, media_kind, format, created_at
                     ) VALUES ('blake3', ?1, ?2, ?3, ?4, ?5)",
                )?;
                let mut ins_meta = tx.prepare_cached(
                    "INSERT INTO content_metadata (
                        content_id, extractor, captured_at, camera_make, camera_model,
                        lens_model_raw, lens_model, focal_length_mm, f_number,
                        shutter_speed_s, shutter_speed_str, iso, extracted_at
                     ) VALUES (?1, 'synthetic', ?2, 'Canon', ?3, ?4, ?4, ?5, 5.6, 0.0005, '1/2000', ?6, ?7)",
                )?;
                let mut ins_file = tx.prepare_cached(
                    "INSERT INTO files (
                        storage_id, rel_path, file_name, file_stem, ext,
                        byte_size, mtime_ns, content_id, asset_id, role,
                        presence, last_seen_scan_id, last_seen_at, last_verified_at,
                        created_at, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'present', ?11, ?12, ?12, ?12, ?12)",
                )?;

                for i in asset_idx..chunk_end {
                    let year = 2003 + (i % 24);
                    let month = 1 + ((i / 24) % 12);
                    let day = 1 + ((i / 288) % 28);
                    let sec_of_day = (i * 17) % 86_400;
                    let hour = sec_of_day / 3600;
                    let minute = (sec_of_day % 3600) / 60;
                    let second = sec_of_day % 60;
                    let captured_at = format!(
                        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}"
                    );
                    let cam = CAMERAS[i % CAMERAS.len()];
                    let lens = LENSES[(i / 3) % LENSES.len()];
                    let focal = 100.0 + ((i % 7) as f64) * 100.0;
                    let iso = 100i64 * (1 << (i % 6));
                    let public_id = Uuid::now_v7().to_string();

                    ins_asset.execute(params![public_id, captured_at, cam, lens, focal, iso, now])?;
                    let asset_id = tx.last_insert_rowid();
                    assets_created += 1;

                    let (storage_id, role, scan_id) = if i % 2 == 0 {
                        (hot.id.as_str(), "original", run_hot)
                    } else {
                        (nas.id.as_str(), "backup", run_nas)
                    };

                    // File 1: RAW (cr3 / cr2)
                    if (files_created as usize) < target_files {
                        let (ext, fmt, size) = if year >= 2019 {
                            (".cr3", "cr3", 45_000_000i64)
                        } else {
                            (".cr2", "cr2", 24_000_000i64)
                        };
                        let hash_hex = format!("{i:032x}00000000000000000000000000000001");
                        ins_content.execute(params![hash_hex, size, "raw", fmt, now])?;
                        let content_id = tx.last_insert_rowid();
                        contents_created += 1;
                        ins_meta.execute(params![
                            content_id,
                            captured_at,
                            cam,
                            lens,
                            focal,
                            iso,
                            now
                        ])?;

                        let stem = format!("IMG_{i:06}");
                        let file_name = format!("{stem}{ext}");
                        let rel_path = format!("{year:04}/{year:04}_{month:02}_{day:02}/{file_name}");
                        ins_file.execute(params![
                            storage_id,
                            rel_path,
                            file_name,
                            stem,
                            ext,
                            size,
                            1_700_000_000i64 + i as i64,
                            content_id,
                            asset_id,
                            role,
                            scan_id,
                            now
                        ])?;
                        files_created += 1;
                    }

                    // File 2: Companion JPEG
                    if (files_created as usize) < target_files {
                        let size = 8_500_000i64;
                        let hash_hex = format!("{i:032x}00000000000000000000000000000002");
                        ins_content.execute(params![hash_hex, size, "image", "jpeg", now])?;
                        let content_id = tx.last_insert_rowid();
                        contents_created += 1;
                        ins_meta.execute(params![
                            content_id,
                            captured_at,
                            cam,
                            lens,
                            focal,
                            iso,
                            now
                        ])?;

                        let stem = format!("IMG_{i:06}");
                        let file_name = format!("{stem}.JPG");
                        let rel_path = format!("{year:04}/{year:04}_{month:02}_{day:02}/{file_name}");
                        ins_file.execute(params![
                            storage_id,
                            rel_path,
                            file_name,
                            stem,
                            ".jpg",
                            size,
                            1_700_000_000i64 + i as i64,
                            content_id,
                            asset_id,
                            role,
                            scan_id,
                            now
                        ])?;
                        files_created += 1;
                    }
                }
            }
            bump_catalog_generation_conn(&tx)?;
            tx.commit()?;
            asset_idx = chunk_end;
        }

        Ok(SeedBenchmarkReport {
            files_created,
            assets_created,
            contents_created,
        })
    }

    fn storage_stats(&self, with_counts: bool) -> DbResult<Vec<StorageStatsRow>> {
        let mut stmt = self.conn.prepare(if with_counts {
            "SELECT s.id, s.root_path, s.media_type, s.tier, s.priority,
                    s.access_mode, s.backup_mode, s.status, s.failure_domain,
                    COALESCE(SUM(CASE WHEN f.presence = 'present' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN f.presence = 'missing' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN f.presence = 'present' THEN f.byte_size ELSE 0 END), 0),
                    s.last_seen_at
             FROM storages s
             LEFT JOIN files f ON f.storage_id = s.id
             GROUP BY s.id
             ORDER BY s.id ASC"
        } else {
            "SELECT id, root_path, media_type, tier, priority, access_mode, backup_mode,
                    status, failure_domain, 0, 0, 0, last_seen_at FROM storages ORDER BY id"
        })?;
        let rows = stmt.query_map([], |r| {
            Ok(StorageStatsRow {
                storage_id: r.get(0)?,
                root_path: r.get(1)?,
                media_type: r.get(2)?,
                tier: r.get(3)?,
                priority: r.get(4)?,
                access_mode: r.get(5)?,
                backup_mode: r.get(6)?,
                status: r.get(7)?,
                failure_domain: r.get(8)?,
                present_files: r.get(9)?,
                missing_files: r.get(10)?,
                total_bytes: r.get(11)?,
                last_seen_at: r.get(12)?,
            })
        })?;

        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    fn query_buckets(&self, sql: &str) -> DbResult<Vec<BucketCount>> {
        self.query_buckets_with_params(sql, Vec::new())
    }

    fn query_buckets_with_params(
        &self,
        sql: &str,
        bind_values: Vec<rusqlite::types::Value>,
    ) -> DbResult<Vec<BucketCount>> {
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(bind_values), |r| {
            Ok(BucketCount {
                label: r.get(0)?,
                count: r.get(1)?,
                total_bytes: r.get(2)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }
}

fn opt_eq_if_both(a: &Option<String>, b: &Option<String>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => x == y,
        _ => true,
    }
}

/// Fast O(1) indexed lookup for a confident RAW<->JPEG partner already present in the DB
/// (including earlier items in the same `upsert_scanned_batch` transaction).
/// Returns `Some(asset_id)` only when exactly one unambiguous partner matches.
fn find_in_batch_raw_jpeg_asset(
    tx: &rusqlite::Transaction<'_>,
    item: &UpsertFileInput,
) -> DbResult<Option<i64>> {
    let partner_kind = match item.media_kind {
        MediaKind::Raw => "image",
        MediaKind::Image => "raw",
        _ => return Ok(None),
    };
    let Some(meta) = item.metadata.as_ref() else {
        return Ok(None);
    };
    let Some(captured_at) = meta.captured_at.as_deref() else {
        return Ok(None);
    };

    let stem_upper = item.file_stem.to_ascii_uppercase();
    let stem_lower = item.file_stem.to_ascii_lowercase();
    let target_folder = pairing_folder_key(&item.rel_path, item.media_kind.as_str());

    let mut stmt = tx.prepare_cached(
        "SELECT f.asset_id, f.rel_path, a.camera_model, a.camera_serial, a.captured_subsec
         FROM files f
         JOIN contents c ON c.id = f.content_id
         JOIN assets a ON a.id = f.asset_id
         WHERE f.file_stem IN (?1, ?2, ?3)
           AND f.storage_id = ?4
           AND f.presence = 'present'
           AND c.media_kind = ?5
           AND a.captured_at = ?6",
    )?;

    let rows = stmt.query_map(
        params![
            item.file_stem,
            stem_upper,
            stem_lower,
            item.storage_id,
            partner_kind,
            captured_at,
        ],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        },
    )?;

    let mut matched_asset_id: Option<i64> = None;
    for row in rows {
        let (aid, rel_path, cam, serial, subsec) = row?;
        if pairing_folder_key(&rel_path, partner_kind) != target_folder {
            continue;
        }
        if !opt_eq_if_both(&meta.camera_model, &cam)
            || !opt_eq_if_both(&meta.camera_serial, &serial)
            || !opt_eq_if_both(&meta.captured_subsec, &subsec)
        {
            continue;
        }
        match matched_asset_id {
            None => matched_asset_id = Some(aid),
            Some(prev) if prev == aid => {}
            Some(_) => return Ok(None), // Ambiguous: multiple distinct partner assets
        }
    }

    Ok(matched_asset_id)
}

fn is_thm_camera_original_parent(ext: &str, role: &str) -> bool {
    if role.eq_ignore_ascii_case("exported") {
        return false;
    }
    let norm = ext.to_ascii_lowercase();
    let (kind, fmt) = classify_extension(&norm);
    kind == MediaKind::Raw || matches!(fmt, "mov" | "avi")
}

#[derive(Debug, Default, Clone, Copy)]
struct SidecarParentBucket {
    /// `None` = no candidate seen, `Some(Some(aid))` = unique parent, `Some(None)` = ambiguous
    all: Option<Option<i64>>,
    /// Same tracking restricted to camera-original non-exported formats (RAW / MOV / AVI) for `.thm`.
    thm_original: Option<Option<i64>>,
}

impl SidecarParentBucket {
    fn record(&mut self, aid: i64, ext: &str, role: &str) {
        Self::merge_slot(&mut self.all, aid);
        if is_thm_camera_original_parent(ext, role) {
            Self::merge_slot(&mut self.thm_original, aid);
        }
    }

    fn merge_slot(slot: &mut Option<Option<i64>>, aid: i64) {
        match slot {
            None => *slot = Some(Some(aid)),
            Some(Some(prev)) if *prev == aid => {}
            Some(_) => *slot = Some(None),
        }
    }

    fn resolve_for_sidecar(&self, sidecar_ext: &str) -> Option<i64> {
        if let Some(Some(aid)) = self.all {
            return Some(aid);
        }
        if sidecar_ext.eq_ignore_ascii_case(".thm") {
            if let Some(Some(aid)) = self.thm_original {
                return Some(aid);
            }
        }
        None
    }
}

fn resolve_unlink_derivative_plan(
    conn: &Connection,
    file_id: i64,
    all_copies: bool,
) -> DbResult<UnlinkDerivativePlan> {
    struct UnlinkTargetRow {
        old_asset_opt: Option<i64>,
        content_id_opt: Option<i64>,
        storage_id: String,
        rel_path: String,
        role: String,
        presence: String,
    }

    let row = conn
        .query_row(
            "SELECT asset_id, content_id, storage_id, rel_path, role, presence
             FROM files
             WHERE id = ?1",
            params![file_id],
            |r| {
                Ok(UnlinkTargetRow {
                    old_asset_opt: r.get(0)?,
                    content_id_opt: r.get(1)?,
                    storage_id: r.get(2)?,
                    rel_path: r.get(3)?,
                    role: r.get(4)?,
                    presence: r.get(5)?,
                })
            },
        )
        .optional()?;
    let Some(UnlinkTargetRow {
        old_asset_opt,
        content_id_opt,
        storage_id,
        rel_path,
        role,
        presence,
    }) = row
    else {
        return Err(DbError::InvalidInput(format!(
            "file #{file_id} not found in catalog"
        )));
    };
    if role != "exported" {
        return Err(DbError::InvalidInput(format!(
            "file #{file_id} ({storage_id}:{rel_path}) has role '{role}', not 'exported'"
        )));
    }
    if presence != "present" {
        return Err(DbError::InvalidInput(format!(
            "file #{file_id} ({storage_id}:{rel_path}) is not present (presence={presence})"
        )));
    }
    let old_asset_id = old_asset_opt.ok_or_else(|| {
        DbError::InvalidInput(format!("file #{file_id} has no parent asset_id"))
    })?;

    let affected_files: Vec<UnlinkAffectedFile> = if let Some(cid) = content_id_opt {
        let mut stmt = conn.prepare(
            "SELECT id, storage_id, rel_path, role, presence
             FROM files
             WHERE content_id = ?1
               AND (asset_id = ?2 OR id = ?3)
             ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map(params![cid, old_asset_id, file_id], |r| {
                Ok(UnlinkAffectedFile {
                    file_id: r.get(0)?,
                    storage_id: r.get(1)?,
                    rel_path: r.get(2)?,
                    role: r.get(3)?,
                    presence: r.get(4)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    } else {
        vec![UnlinkAffectedFile {
            file_id,
            storage_id: storage_id.clone(),
            rel_path: rel_path.clone(),
            role,
            presence,
        }]
    };

    if affected_files.len() > 1 && !all_copies {
        let copies_desc: Vec<String> = affected_files
            .iter()
            .map(|f| {
                format!(
                    "#{} {}:/{} (role={}, presence={})",
                    f.file_id, f.storage_id, f.rel_path, f.role, f.presence
                )
            })
            .collect();
        return Err(DbError::InvalidInput(format!(
            "refusing single-file unlink for file #{file_id} ({storage_id}:/{rel_path}): {} copies share the same content on asset #{old_asset_id} [{}]. Re-run with `--all-copies` to unlink all copies of this content together.",
            affected_files.len(),
            copies_desc.join(", ")
        )));
    }

    Ok(UnlinkDerivativePlan {
        file_id,
        storage_id,
        rel_path,
        old_asset_id,
        content_id: content_id_opt,
        affected_files,
    })
}

/// Fast O(1) indexed lookup for a parent asset in the same directory when ingesting a sidecar.
/// Returns `Some(asset_id)` only if exactly one distinct parent asset matches (Fail Closed),
/// with camera-original format preference (RAW / `.mov` / `.avi`) for `.thm` disambiguation.
/// Also checks existing copies of the same `content_id` across storages and defers (`Ok(None)`)
/// if any existing copy is already linked to a different `asset_id`.
fn find_in_batch_sidecar_parent_asset(
    tx: &rusqlite::Transaction<'_>,
    item: &UpsertFileInput,
    content_id: i64,
) -> DbResult<Option<i64>> {
    let Some(parent_stem) = sidecar_parent_stem(&item.file_name) else {
        return Ok(None);
    };
    let stem_upper = parent_stem.to_ascii_uppercase();
    let stem_lower = parent_stem.to_ascii_lowercase();
    let target_dir = dir_key(&item.rel_path);

    let mut stmt = tx.prepare_cached(
        "SELECT asset_id, rel_path, ext, role
         FROM files
         WHERE file_stem IN (?1, ?2, ?3)
           AND storage_id = ?4
           AND presence = 'present'
           AND role != 'sidecar'
           AND asset_id IS NOT NULL",
    )?;
    let rows = stmt.query_map(
        params![parent_stem, stem_upper, stem_lower, item.storage_id],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        },
    )?;

    let mut bucket = SidecarParentBucket::default();
    for row in rows {
        let (aid, rel_path, ext, role) = row?;
        if dir_key(&rel_path) != target_dir {
            continue;
        }
        bucket.record(aid, &ext, &role);
    }
    let Some(candidate_aid) = bucket.resolve_for_sidecar(&item.ext) else {
        return Ok(None);
    };

    // Fail Closed: never split one sidecar content_id across multiple distinct Assets
    let mut existing_stmt = tx.prepare_cached(
        "SELECT DISTINCT asset_id
         FROM files
         WHERE content_id = ?1
           AND asset_id IS NOT NULL",
    )?;
    let existing_rows = existing_stmt.query_map(params![content_id], |r| r.get::<_, i64>(0))?;
    for er in existing_rows {
        let existing_aid = er?;
        if existing_aid != candidate_aid {
            return Ok(None);
        }
    }
    Ok(Some(candidate_aid))
}

fn append_stats_asset_where(
    alias: &str,
    filter: &StatsFilter,
    sql: &mut String,
    binds: &mut Vec<rusqlite::types::Value>,
) {
    if let Some(yr) = &filter.year {
        sql.push_str(&format!(" AND substr({alias}.captured_at, 1, 4) = ?"));
        binds.push(yr.clone().into());
    }
    if let Some(cam) = &filter.camera {
        sql.push_str(&format!(
            " AND LOWER(COALESCE({alias}.camera_model, '')) LIKE LOWER(?)"
        ));
        binds.push(format!("%{cam}%").into());
    }
    if let Some(lens) = &filter.lens {
        sql.push_str(&format!(
            " AND LOWER(COALESCE({alias}.lens_model, '')) LIKE LOWER(?)"
        ));
        binds.push(format!("%{lens}%").into());
    }
}

fn dir_key(rel_path: &str) -> String {
    let dir = match rel_path.rfind('/') {
        Some(idx) => &rel_path[..idx],
        None => "",
    };
    if cfg!(windows) {
        dir.to_ascii_lowercase()
    } else {
        dir.to_string()
    }
}

/// A conservative first pass over files only. Without knowing the media kind,
/// strip every trailing split-folder component so any two exact keys that can
/// match are in the same coarse group (including nested RAW/JPEG folders).
/// Keep every group of three or more: even one asset may be ambiguous.
fn pairing_candidate_ids(conn: &Connection, storage_id: &str) -> DbResult<Option<Vec<i64>>> {
    use std::collections::hash_map::Entry;

    // Retain at most two IDs per group. Once a group needs an exact check,
    // append its remaining files directly to the shared candidate list.
    enum Group {
        Single { file: i64, asset: i64 },
        Paired(i64, i64),
        Selected,
    }
    let mut groups = HashMap::new();
    let mut ids = Vec::new();
    // Without the storage index SQLite may walk every present file across
    // all storages to satisfy content_id IS NOT NULL.
    let mut stmt = conn.prepare(
        "SELECT id, asset_id, rel_path, file_stem FROM files INDEXED BY idx_files_storage_presence
         WHERE storage_id = ? AND presence = 'present'
           AND asset_id IS NOT NULL AND content_id IS NOT NULL",
    )?;
    let mut rows = stmt.query([storage_id])?;
    let mut total = 0;
    while let Some(row) = rows.next()? {
        let mut folder = dir_key(&row.get::<_, String>(2)?);
        loop {
            let leaf = folder.rsplit('/').next().unwrap_or_default();
            if !["raw", "jpeg", "jpg"].iter().any(|s| leaf.eq_ignore_ascii_case(s)) {
                break;
            }
            folder.truncate(folder.rfind('/').unwrap_or(0));
        }
        let mut stem: String = row.get(3)?;
        stem.make_ascii_lowercase();
        let file = row.get(0)?;
        let asset: i64 = row.get(1)?;
        total += 1;
        let group = match groups.entry((folder, stem)) {
            Entry::Vacant(slot) => {
                slot.insert(Group::Single { file, asset });
                continue;
            }
            Entry::Occupied(slot) => slot.into_mut(),
        };
        match *group {
            Group::Single { file: first, asset: prior } if prior == asset => {
                *group = Group::Paired(first, file);
            }
            Group::Single { file: first, .. } => {
                ids.extend([first, file]);
                *group = Group::Selected;
            }
            Group::Paired(first, second) => {
                ids.extend([first, second, file]);
                *group = Group::Selected;
            }
            Group::Selected => ids.push(file),
        }
    }
    // Prefer the original sequential sweep to many random lookups on a
    // largely unpaired storage.
    if ids.len() > total / 4 {
        return Ok(None);
    }
    ids.sort_unstable();
    Ok(Some(ids))
}

/// Normalize parent directory for RAW+JPEG pairing.
/// Supports both same-directory pairs (`2026/2026_11_24/IMG_0001.{CR3,JPG}`)
/// and legacy sibling `RAW/` + `JPEG/` (`JPG/`) folders (`2015/08_10/RAW/IMG_0001.CR2` + `2015/08_10/JPEG/IMG_0001.JPG`).
fn pairing_folder_key(rel_path: &str, media_kind: &str) -> String {
    let dir = match rel_path.rfind('/') {
        Some(idx) => &rel_path[..idx],
        None => "",
    };
    let (parent, leaf) = match dir.rfind('/') {
        Some(idx) => (&dir[..idx], &dir[idx + 1..]),
        None => ("", dir),
    };
    let leaf_lower = leaf.to_ascii_lowercase();
    let is_split_dir = (media_kind == "raw" && leaf_lower == "raw")
        || (media_kind == "image" && (leaf_lower == "jpeg" || leaf_lower == "jpg"));

    let chosen = if is_split_dir { parent } else { dir };
    if cfg!(windows) {
        chosen.to_ascii_lowercase()
    } else {
        chosen.to_string()
    }
}

fn opt_eq_ci_if_both(a: &Option<String>, b: &Option<String>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => x.trim().eq_ignore_ascii_case(y.trim()),
        _ => true,
    }
}

/// Normalize camera serial numbers by stripping leading `'0'`s so e.g. `"0310112080"` (CR2)
/// and `"310112080"` (Lightroom/DPP exported JPEG) match cleanly.
fn opt_serial_eq_if_both(a: &Option<String>, b: &Option<String>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => {
            let nx = x.trim().trim_start_matches('0');
            let ny = y.trim().trim_start_matches('0');
            nx == ny
        }
        _ => true,
    }
}

fn normalize_subsec(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    let stripped = s.trim_end_matches('0');
    if stripped.is_empty() {
        Some("0".to_string())
    } else {
        Some(stripped.to_string())
    }
}

fn opt_subsec_eq_if_both(a: &Option<String>, b: &Option<String>) -> bool {
    match (normalize_subsec(a.as_deref()), normalize_subsec(b.as_deref())) {
        (Some(x), Some(y)) => x == y,
        _ => true,
    }
}

/// Check if a derivative JPEG stem matches or cleanly contains an original file stem
/// (e.g. `IMG_1364_1920x1200`, `_05A6547_1`, `1M5A1060-Edit`, `F-15_MG_8001`).
fn derivative_stem_matches(deriv_stem: &str, orig_stem: &str) -> bool {
    let ds = deriv_stem.trim().to_ascii_lowercase();
    let os = orig_stem.trim().to_ascii_lowercase();
    if ds.is_empty() || os.is_empty() {
        return false;
    }
    if ds == os {
        return true;
    }
    if os.len() < 4 {
        return false;
    }
    let Some(idx) = ds.find(&os) else {
        return false;
    };
    let os_bytes = os.as_bytes();
    let ds_bytes = ds.as_bytes();
    let before_ok = idx == 0
        || !ds_bytes[idx - 1].is_ascii_alphanumeric()
        || !os_bytes[0].is_ascii_alphanumeric();
    let after = idx + os.len();
    let after_ok = after == ds.len() || !ds_bytes[after].is_ascii_alphanumeric();
    before_ok && after_ok
}

/// Extract a DCF 8-character camera frame identifier `(series_key, frame_number)` from a stem
/// such as `1M5A6388`, `IMG_1234_edit`, `_MG_0010`, `CRW_6525`, `DSC01234`, or legacy Canon
/// `NNN_MMMM` (e.g. `146_4698`, `147_4703`).
fn extract_dcf_camera_frame(stem: &str) -> Option<(String, u32)> {
    let s = stem.trim();
    let bytes = s.as_bytes();
    if bytes.len() < 8 {
        return None;
    }
    if bytes.len() > 8 && bytes[8].is_ascii_alphanumeric() {
        return None;
    }
    let prefix = &bytes[..4];
    let digits = &bytes[4..8];
    if !digits.iter().all(|b| b.is_ascii_digit()) {
        return None;
    }

    // Legacy Canon `NNN_MMMM` (3-digit folder number + '_' + 4-digit frame number, e.g. `146_4698`).
    // Normalize to a common series key `"#nnn_"` and encode `(folder * 10_000 + frame)` so
    // folder-rollover bursts (`146_4700` vs `147_4703`) are cleanly detected as distinct frames.
    if prefix[0].is_ascii_digit()
        && prefix[1].is_ascii_digit()
        && prefix[2].is_ascii_digit()
        && prefix[3] == b'_'
    {
        let folder = std::str::from_utf8(&prefix[..3]).ok()?.parse::<u32>().ok()?;
        let frame = std::str::from_utf8(digits).ok()?.parse::<u32>().ok()?;
        return Some(("#nnn_".to_string(), folder * 10_000 + frame));
    }

    if !prefix
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
        || !prefix.iter().any(|b| b.is_ascii_alphabetic())
    {
        return None;
    }
    let prefix_str = std::str::from_utf8(prefix).ok()?.to_ascii_lowercase();
    let num = std::str::from_utf8(digits).ok()?.parse::<u32>().ok()?;
    Some((prefix_str, num))
}

fn dcf_prefixes_same_camera_series(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    // Canon AdobeRGB replaces first char with '_' (e.g. `img_` <-> `_mg_`, `1m5a` <-> `_m5a`)
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    ab.len() == 4
        && bb.len() == 4
        && ab[1..] == bb[1..]
        && (ab[0] == b'_' || bb[0] == b'_')
}

/// Fail-Closed guard against high-speed burst false positives (e.g. 30fps `1M5A6388.JPG` vs
/// `1M5A6387.CR3` sharing the same 1/100s `timestamp+subsec`).
fn has_conflicting_camera_frame_stems<'a, I1, I2>(j_stems: I1, r_stems: I2) -> bool
where
    I1: IntoIterator<Item = &'a str>,
    I2: IntoIterator<Item = &'a str>,
{
    let j_frames: Vec<(String, u32)> = j_stems
        .into_iter()
        .filter_map(extract_dcf_camera_frame)
        .collect();
    let r_frames: Vec<(String, u32)> = r_stems
        .into_iter()
        .filter_map(extract_dcf_camera_frame)
        .collect();
    let mut found_match = false;
    let mut found_conflict = false;
    for (jp, jn) in &j_frames {
        for (rp, rn) in &r_frames {
            if dcf_prefixes_same_camera_series(jp, rp) {
                if jn == rn {
                    found_match = true;
                } else {
                    found_conflict = true;
                }
            }
        }
    }
    found_conflict && !found_match
}

fn is_enhanced_dng_stem(stem: &str) -> bool {
    let lower = stem.to_ascii_lowercase();
    const SUFFIXES: &[&str] = &[
        "-enhanced-nr",
        "_enhanced-nr",
        "_enhanced_nr",
        "-enhanced-sr",
        "_enhanced-sr",
        "_enhanced_sr",
        "-enhanced",
        "_enhanced",
        "-denoise",
        "_denoise",
        "-強化-nr",
        "_強化-nr",
        "_強化_nr",
        "-強化-sr",
        "_強化-sr",
        "_強化_sr",
        "-強化",
        "_強化",
    ];
    SUFFIXES.iter().any(|s| lower.ends_with(s) || lower.contains(s))
}

fn is_derivative_like_path(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    const KEYWORDS: &[&str] = &[
        "/retouch",
        "retouched/",
        "/edit/",
        "/edited/",
        "/export/",
        "/exported/",
        "/work/",
        "/small/",
        "/web/",
        "/sns/",
        "/wallpaper/",
        "/for_print/",
        "/photoshop/",
        "/lightroom/",
        "/resize",
    ];
    KEYWORDS.iter().any(|k| lower.contains(k))
}

#[allow(clippy::too_many_arguments)]
fn apply_restore_files_update(
    tx: &rusqlite::Transaction<'_>,
    file_id: Option<i64>,
    asset_id: Option<i64>,
    content_id: Option<i64>,
    orig_role: &str,
    expected_hidden_role: &str,
    mode: &RestoreCommitMode,
    now: &str,
) -> DbResult<Option<i64>> {
    match mode {
        RestoreCommitMode::External => Ok(None),
        RestoreCommitMode::Original => {
            if let (Some(fid), Some(cid)) = (file_id, content_id) {
                let updated = tx.execute(
                    "UPDATE files
                     SET role = ?1, presence = 'present', last_seen_at = ?2, last_verified_at = ?2, updated_at = ?2
                     WHERE id = ?3 AND content_id = ?4 AND role = ?5",
                    params![orig_role, now, fid, cid, expected_hidden_role],
                )?;
                if updated > 0 {
                    return Ok(Some(fid));
                }
            }
            Ok(file_id)
        }
        RestoreCommitMode::VaultPath(dest) => {
            let existing_at_dest: Option<i64> = tx
                .query_row(
                    "SELECT id FROM files WHERE storage_id = ?1 AND rel_path = ?2",
                    params![dest.storage_id, dest.rel_path],
                    |r| r.get(0),
                )
                .optional()?;

            if let Some(dest_fid) = existing_at_dest {
                tx.execute(
                    "UPDATE files
                     SET file_name = ?1, file_stem = ?2, ext = ?3, byte_size = ?4, mtime_ns = ?5,
                         content_id = ?6, asset_id = ?7, role = ?8, presence = 'present',
                         last_seen_at = ?9, last_verified_at = ?9, updated_at = ?9
                     WHERE id = ?10",
                    params![
                        dest.file_name,
                        dest.file_stem,
                        dest.ext,
                        dest.byte_size,
                        dest.mtime_ns,
                        content_id,
                        asset_id,
                        orig_role,
                        now,
                        dest_fid,
                    ],
                )?;
                return Ok(Some(dest_fid));
            }

            if let (Some(fid), Some(cid)) = (file_id, content_id) {
                let updated = tx.execute(
                    "UPDATE files
                     SET storage_id = ?1, rel_path = ?2, file_name = ?3, file_stem = ?4, ext = ?5,
                         byte_size = ?6, mtime_ns = ?7, role = ?8, presence = 'present',
                         last_seen_at = ?9, last_verified_at = ?9, updated_at = ?9
                     WHERE id = ?10 AND content_id = ?11 AND role = ?12",
                    params![
                        dest.storage_id,
                        dest.rel_path,
                        dest.file_name,
                        dest.file_stem,
                        dest.ext,
                        dest.byte_size,
                        dest.mtime_ns,
                        orig_role,
                        now,
                        fid,
                        cid,
                        expected_hidden_role,
                    ],
                )?;
                if updated > 0 {
                    return Ok(Some(fid));
                }
            }

            tx.execute(
                "INSERT INTO files (
                    storage_id, rel_path, file_name, file_stem, ext,
                    byte_size, mtime_ns, ctime_ns, content_id, asset_id,
                    role, presence, last_seen_at, last_verified_at, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8, ?9, ?10, 'present', ?11, ?11, ?11, ?11)",
                params![
                    dest.storage_id,
                    dest.rel_path,
                    dest.file_name,
                    dest.file_stem,
                    dest.ext,
                    dest.byte_size,
                    dest.mtime_ns,
                    content_id,
                    asset_id,
                    orig_role,
                    now,
                ],
            )?;
            Ok(Some(tx.last_insert_rowid()))
        }
    }
}

/// Domains that can change independently. Unknown or mixed mutations still
/// use bump_catalog_generation_conn directly and invalidate everything.
enum SummaryChange {
    Metadata,
    AssetMerge,
    SidecarLink,
    Placement,
    StorageDisplay,
}

/// Keep a single publication fence for old readers and concurrent writers.
/// Never promote an already stale entry, even on consecutive partial changes.
fn advance_summaries(tx: &rusqlite::Transaction<'_>, change: SummaryChange) -> DbResult<()> {
    let next = bump_catalog_generation_conn(tx)?;
    if next <= 1 {
        return Ok(());
    }
    let keep_status = matches!(change, SummaryChange::Metadata | SummaryChange::SidecarLink);
    let keep_coverage = !matches!(change, SummaryChange::Placement);
    let keep_asset_stats = matches!(
        change,
        SummaryChange::Placement | SummaryChange::StorageDisplay | SummaryChange::SidecarLink
    );
    tx.execute(
        "UPDATE summary_cache SET generation = ?1 WHERE generation = ?1 - 1 AND (
             (?2 AND cache_key = 'status') OR (?3 AND cache_key = 'coverage') OR
             (?4 AND (cache_key GLOB 'by_year:*' OR cache_key GLOB 'gear_history:*'
                      OR cache_key GLOB 'focal_dist:*'))
         )",
        params![next, keep_status, keep_coverage, keep_asset_stats],
    )?;
    Ok(())
}

fn bump_catalog_generation_conn(conn: &Connection) -> DbResult<i64> {
    let now = Utc::now().to_rfc3339();
    let res = conn.execute(
        "INSERT INTO catalog_meta (key, value, updated_at)
         VALUES ('catalog_generation', '2', ?1)
         ON CONFLICT(key) DO UPDATE SET
           value = CAST(CAST(value AS INTEGER) + 1 AS TEXT),
           updated_at = excluded.updated_at",
        params![now],
    );
    match res {
        Ok(_) => {}
        Err(rusqlite::Error::SqliteFailure(_, Some(ref msg)))
            if msg.contains("no such table") =>
        {
            return Ok(0);
        }
        Err(e) => return Err(e.into()),
    }
    let next: i64 = conn.query_row(
        "SELECT CAST(value AS INTEGER) FROM catalog_meta WHERE key = 'catalog_generation'",
        [],
        |r| r.get(0),
    )?;
    Ok(next)
}

fn configure_connection(conn: &Connection) -> DbResult<()> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;
         PRAGMA temp_store = MEMORY;",
    )?;
    Ok(())
}

/// Register SQLite `REGEXP` scalar function (`expr REGEXP pattern` -> `regexp(pattern, expr)`),
/// compiling each constant regex once per statement via SQLite auxiliary data.
fn register_regexp_function(conn: &Connection) -> DbResult<()> {
    use rusqlite::functions::FunctionFlags;

    conn.create_scalar_function(
        "regexp",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        move |ctx| {
            let re = ctx.get_or_create_aux(0, |vr| -> rusqlite::Result<regex::Regex> {
                let pat = vr.as_str()?;
                regex::RegexBuilder::new(pat)
                    .case_insensitive(true)
                    .size_limit(1 << 20)
                    .build()
                    .map_err(|e| {
                        rusqlite::Error::UserFunctionError(Box::new(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            format!("invalid regex '{pat}': {e}"),
                        )))
                    })
            })?;
            let is_match = match ctx.get_raw(1).as_str_or_null()? {
                Some(text) => re.is_match(text),
                None => false,
            };
            Ok(is_match)
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use wing_photovault_core::model::{AccessMode, BackupMode, MediaType, StorageTier};

    #[test]
    fn size_probes_require_a_present_copy_and_keep_unknown_partials() {
        let mut db = Database::open_in_memory().unwrap();
        db.seed_synthetic_benchmark(512).unwrap();
        db.conn.execute_batch(
            "UPDATE contents SET byte_size = 100, partial_hash = 'other';
             UPDATE contents SET partial_hash = 'target' WHERE id = 1;
             UPDATE contents SET byte_size = 200, partial_hash = NULL WHERE id = 2;
             UPDATE files SET presence = 'missing' WHERE content_id IN (1, 2);",
        ).unwrap();

        for analyze in [false, true] {
            if analyze {
                db.conn.execute_batch("ANALYZE").unwrap();
            }
            assert!(db.has_present_content_size(100).unwrap());
            assert!(db.has_present_content_size_and_partial(100, "other").unwrap());
            assert!(!db.has_present_content_size_and_partial(100, "target").unwrap());
            assert!(!db.has_present_content_size(200).unwrap());
            assert!(!db.has_present_content_size_and_partial(200, "any").unwrap());
            assert!(!db.has_present_content_size(300).unwrap());
            assert!(!db.has_present_content_size_and_partial(300, "other").unwrap());

            db.conn.execute_batch(
                "UPDATE files SET presence = 'present' WHERE content_id IN (1, 2);",
            ).unwrap();
            assert!(db.has_present_content_size_and_partial(100, "target").unwrap());
            assert!(!db.has_present_content_size_and_partial(100, "absent").unwrap());
            assert!(db.has_present_content_size(200).unwrap());
            assert!(db.has_present_content_size_and_partial(200, "any").unwrap());
            db.conn.execute_batch(
                "UPDATE files SET presence = 'missing' WHERE content_id IN (1, 2);",
            ).unwrap();
        }
    }

    #[test]
    fn shares_content_and_asset_across_hot_and_backup_storages() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("main-pc", "Main PC", "windows").unwrap();
        db.upsert_host("eagle", "Eagle NAS", "freebsd").unwrap();

        let hot = StorageConfig {
            id: "ssd_hot_g".into(),
            root: PathBuf::from(r"G:\Photos"),
            media: MediaType::Nvme,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("pc-nvme-g".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        let nas_win = StorageConfig {
            id: "nas_backup_eagle".into(),
            root: PathBuf::from(r"\\eagle\photos"),
            media: MediaType::Nas,
            tier: StorageTier::Backup,
            access_mode: AccessMode::ReadOnly,
            backup_mode: BackupMode::External,
            failure_domain: Some("nas-eagle".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        let mut nas_bsd = nas_win.clone();
        nas_bsd.root = PathBuf::from("/tank/photos");

        db.upsert_storage(&hot, "main-pc", StorageStatus::Online)
            .unwrap();
        db.upsert_storage(&nas_win, "main-pc", StorageStatus::Online)
            .unwrap();
        // Same storage mounted on FreeBSD host under POSIX path
        db.upsert_storage(&nas_bsd, "eagle", StorageStatus::Online)
            .unwrap();

        let mount_count: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM storage_mounts WHERE storage_id = 'nas_backup_eagle'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(mount_count, 2);

        let run1 = db.start_scan_run(&hot.id, "incremental").unwrap();
        let run2 = db.start_scan_run(&nas_win.id, "incremental").unwrap();

        let item_hot = UpsertFileInput {
            storage_id: hot.id.clone(),
            rel_path: "2026/2026_11_24/100EOSR5/IMG_0001.CR3".into(),
            file_name: "IMG_0001.CR3".into(),
            file_stem: "IMG_0001".into(),
            ext: ".cr3".into(),
            byte_size: 42_000_000,
            mtime_ns: 1_700_000_000,
            ctime_ns: None,
            media_kind: MediaKind::Raw,
            format: "cr3".into(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: "abcdef1234567890".into(),
            partial_hash: None,
            metadata: Some(ExtractedMetadata {
                extractor: "native-cr3".into(),
                camera_model: Some("Canon EOS R5".into()),
                lens_model: Some("RF200-800mm F6.3-9 IS USM".into()),
                captured_at: Some("2026-11-24T10:00:00".into()),
                ..Default::default()
            }),
        };

        let mut item_nas = item_hot.clone();
        item_nas.storage_id = nas_win.id.clone();
        item_nas.rel_path = "2026/11_24/RAW/IMG_0001.CR3".into();
        item_nas.role = FileRole::Backup;

        db.upsert_scanned_batch(&[item_hot], run1).unwrap();
        db.upsert_scanned_batch(&[item_nas], run2).unwrap();

        let stats = db.stats().unwrap();
        assert_eq!(stats.total_present_files, 2);
        assert_eq!(stats.total_contents, 1);
        assert_eq!(stats.total_assets, 1);
        assert_eq!(stats.backed_up_contents, 1);

        let rows = db.find(&FindFilter::default()).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].asset_public_id.is_some());
        assert_eq!(rows[0].asset_public_id, rows[1].asset_public_id);
    }

    #[test]
    fn scan_index_matches_legacy_signatures_and_rejects_changed_files() {
        let mut db = Database::open_in_memory().unwrap();
        db.seed_synthetic_benchmark(60).unwrap();
        db.conn.execute_batch(
            "UPDATE files SET rel_path = '日本語/撮影.jpg' WHERE id = 1;
             UPDATE files SET rel_path = '日本語/撮影.JPG' WHERE id = 2;
             UPDATE files SET content_id = NULL WHERE id = 5;
             UPDATE files SET presence = 'missing' WHERE id = 6;
             UPDATE files SET role = 'quarantined' WHERE id = 9;
             UPDATE files SET role = 'deleted' WHERE id = 10;
             UPDATE files SET role = 'trashed' WHERE id = 13;"
        ).unwrap();
        for storage in ["ssd_hot_bench", "nas_backup_bench", "absent"] {
            let old = db.load_storage_file_index(storage).unwrap();
            let index = db.load_scan_index(storage).unwrap();
            assert_eq!(db.scan_file_count(storage).unwrap(), old.len());
            assert_eq!(index.registered_count(), old.len());
            assert_eq!(index.entries.len(), old.values().filter(|s| s.content_id.is_some()).count());
            for (path, sig) in old {
                assert_eq!(
                    index.unchanged_id(&path, sig.byte_size, sig.mtime_ns),
                    sig.content_id.map(|_| sig.file_id)
                );
                assert_eq!(index.unchanged_id(&path, sig.byte_size + 1, sig.mtime_ns), None);
                assert_eq!(index.unchanged_id(&path, sig.byte_size, sig.mtime_ns + 1), None);
            }
            assert_eq!(index.unchanged_id("日本語/撮影.jpG", 0, 0), None);
        }
    }

    #[test]
    fn touch_unchanged_preserves_last_verified_at() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("main-pc", "Main PC", "windows").unwrap();
        let hot = StorageConfig {
            id: "ssd_hot_g".into(),
            root: PathBuf::from(r"G:\Photos"),
            media: MediaType::Nvme,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: None,
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&hot, "main-pc", StorageStatus::Online)
            .unwrap();
        let run1 = db.start_scan_run(&hot.id, "incremental").unwrap();

        let item = UpsertFileInput {
            storage_id: hot.id.clone(),
            rel_path: "a.jpg".into(),
            file_name: "a.jpg".into(),
            file_stem: "a".into(),
            ext: ".jpg".into(),
            byte_size: 100,
            mtime_ns: 1000,
            ctime_ns: None,
            media_kind: MediaKind::Image,
            format: "jpeg".into(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: "00112233".into(),
            partial_hash: None,
            metadata: None,
        };
        db.upsert_scanned_batch(&[item], run1).unwrap();

        let (fid, verified_before): (i64, String) = db
            .conn
            .query_row(
                "SELECT id, last_verified_at FROM files WHERE rel_path = 'a.jpg'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();

        let run2 = db.start_scan_run(&hot.id, "incremental").unwrap();
        db.touch_unchanged_files(&[fid], run2).unwrap();

        let verified_after: String = db
            .conn
            .query_row(
                "SELECT last_verified_at FROM files WHERE id = ?1",
                params![fid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(verified_before, verified_after);
        db.mark_file_presence(fid, Presence::Missing).unwrap();
        db.refresh_standard_summaries().unwrap();
        assert_eq!(db.status().unwrap().total_missing_files, 1);
        db.touch_unchanged_files(&[fid], run2).unwrap();
        assert_eq!(db.status().unwrap().total_missing_files, 0);
        assert!(db.read_summary_cache::<StorageCoverageReport>("coverage").unwrap().is_none());
        let restored: (String, String) = db.conn.query_row(
            "SELECT presence, last_verified_at FROM files WHERE id = ?",
            [fid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(restored, ("present".into(), verified_before));
    }

    #[test]
    fn repeated_scan_keeps_asset_timestamp_but_records_verification_and_changes() {
        let mut db = Database::open_in_memory().unwrap();
        db.seed_synthetic_benchmark(2).unwrap();
        let mut item = UpsertFileInput {
            storage_id: "ssd_hot_bench".into(),
            rel_path: "repeat.jpg".into(),
            file_name: "repeat.jpg".into(),
            file_stem: "repeat".into(),
            ext: ".jpg".into(),
            byte_size: 100,
            mtime_ns: 123,
            ctime_ns: None,
            media_kind: MediaKind::Image,
            format: "jpeg".into(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: "feedbeef".into(),
            partial_hash: None,
            metadata: Some(ExtractedMetadata {
                extractor: "test".into(),
                iso: Some(400),
                camera_model: Some("camera".into()),
                ..Default::default()
            }),
        };
        let run = db.start_scan_run(&item.storage_id, "ingest").unwrap();
        assert_eq!(db.upsert_scanned_batch(std::slice::from_ref(&item), run).unwrap(), (1, 0));
        db.conn.execute_batch(
            "UPDATE assets SET updated_at = 'old' WHERE camera_model = 'camera';
             UPDATE files SET last_verified_at = 'old' WHERE rel_path = 'repeat.jpg';
             CREATE TEMP TRIGGER detect_reindex BEFORE UPDATE OF content_id, role, presence ON files
             BEGIN SELECT RAISE(ABORT, 'unexpected indexed update'); END;"
        ).unwrap();
        let next = db.start_scan_run(&item.storage_id, "full").unwrap();
        db.refresh_standard_summaries().unwrap();
        let generation = db.catalog_generation().unwrap();
        item.metadata.as_mut().unwrap().camera_model = None;
        assert_eq!(db.upsert_scanned_batch(std::slice::from_ref(&item), next).unwrap(), (0, 1));
        assert_eq!(db.catalog_generation().unwrap(), generation);
        let observed: bool = db.conn.query_row(
            "SELECT a.updated_at = 'old' AND a.camera_model = 'camera'
                AND f.last_seen_scan_id = ? AND f.last_verified_at <> 'old'
                AND f.last_verified_at = f.last_seen_at
             FROM files f JOIN assets a ON a.id = f.asset_id WHERE f.rel_path = 'repeat.jpg'",
            [next], |r| r.get(0),
        ).unwrap();
        assert!(observed);
        db.conn.execute_batch("DROP TRIGGER detect_reindex").unwrap();
        item.metadata.as_mut().unwrap().camera_model = Some("replacement".into());
        db.upsert_scanned_batch(std::slice::from_ref(&item), next).unwrap();
        assert_eq!(db.catalog_generation().unwrap(), generation + 1);
        assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_some());
        assert!(db.read_summary_cache::<StorageCoverageReport>("coverage").unwrap().is_some());
        assert!(db.read_summary_cache::<StatsReport>("stats:default").unwrap().is_none());
        db.refresh_standard_summaries().unwrap();
        assert_eq!(serde_json::to_value(db.stats().unwrap()).unwrap(),
            serde_json::to_value(db.stats_filtered_uncached(&StatsFilter::default()).unwrap()).unwrap());
        item.metadata.as_mut().unwrap().iso = Some(800);
        item.ctime_ns = Some(456);
        assert_eq!(db.upsert_scanned_batch(&[item], next).unwrap(), (0, 1));
        assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_none());
        assert!(db.read_summary_cache::<StorageCoverageReport>("coverage").unwrap().is_none());
        let changed: bool = db.conn.query_row(
            "SELECT a.iso = 800 AND a.updated_at <> 'old' AND f.ctime_ns = 456
             FROM files f JOIN assets a ON a.id = f.asset_id WHERE f.rel_path = 'repeat.jpg'",
            [], |r| r.get(0),
        ).unwrap();
        assert!(changed);
    }

    #[test]
    fn pairing_reopens_a_paired_group_when_a_third_file_arrives() {
        let mut db = Database::open_in_memory().unwrap();
        db.seed_synthetic_benchmark(120).unwrap();
        let storage = "ssd_hot_bench";
        db.conn.execute_batch(
            "UPDATE files SET file_stem = 'Photo', rel_path = 'folder/' || id || '.jpg'
             WHERE id IN (1, 2, 5, 6);"
        ).unwrap();
        assert_eq!(pairing_candidate_ids(&db.conn, storage).unwrap(), Some(vec![1, 2, 5, 6]));
        let report = db.pair_raw_jpeg_assets(storage).unwrap();
        assert_eq!((report.pairs_merged, report.ambiguous_skipped), (0, 1));
    }

    #[test]
    fn pairing_rechecks_ambiguous_groups_and_merges_after_removal() {
        // The same group triggers the full sweep in a small catalog and
        // targeted metadata reads when most other files are already paired.
        for count in [8, 120] {
            let mut db = Database::open_in_memory().unwrap();
            db.seed_synthetic_benchmark(count).unwrap();
            let storage = "ssd_hot_bench";
            db.conn.execute_batch(
                "UPDATE assets SET camera_model = 'Demo', captured_at = '2025-01-01'
                   WHERE id IN (1, 2);
                 UPDATE assets SET rating = 5 WHERE id = 2;
                 UPDATE files SET rel_path = 'trip/RAW/RAW/A.cr2', file_stem = 'A'
                   WHERE id = 1;
                 UPDATE files SET rel_path = 'trip/RAW/Jpg/a.jpg', file_stem = 'a',
                    asset_id = 2 WHERE id = 2;
                 UPDATE files SET rel_path = 'trip/RAW/RAW/A.cr3', file_stem = 'A',
                    asset_id = 1 WHERE id = 5;"
            ).unwrap();
            let ids = pairing_candidate_ids(&db.conn, storage).unwrap();
            if count == 8 {
                assert!(ids.is_none());
            } else {
                assert_eq!(ids, Some(vec![1, 2, 5]));
            }
            let ambiguous = db.pair_raw_jpeg_assets(storage).unwrap();
            assert_eq!((ambiguous.pairs_merged, ambiguous.ambiguous_skipped), (0, 1));

            db.mark_file_presence(5, Presence::Missing).unwrap();
            db.refresh_standard_summaries().unwrap();
            let paired = db.pair_raw_jpeg_assets(storage).unwrap();
            assert!(db.read_summary_cache::<StorageCoverageReport>("coverage").unwrap().is_some());
            assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_none());
            assert_eq!((paired.pairs_merged, paired.ambiguous_skipped), (1, 0));
            let kept: i64 = db.conn.query_row(
                "SELECT count(*) FROM files WHERE id IN (1, 2, 5) AND asset_id = 2",
                [], |r| r.get(0),
            ).unwrap();
            assert_eq!(kept, 3);
            assert_eq!(pairing_candidate_ids(&db.conn, storage).unwrap(), Some(vec![]));
            assert_eq!(db.pair_raw_jpeg_assets(storage).unwrap().pairs_merged, 0);
        }
    }

    #[test]
    fn pairs_same_dir_and_sibling_raw_jpeg_and_rejects_mismatches() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("main-pc", "Main PC", "windows").unwrap();
        let hot = StorageConfig {
            id: "ssd_hot_g".into(),
            root: PathBuf::from(r"G:\Photos"),
            media: MediaType::Nvme,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: None,
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&hot, "main-pc", StorageStatus::Online)
            .unwrap();
        let run1 = db.start_scan_run(&hot.id, "incremental").unwrap();

        let make_item = |rel_path: &str,
                         stem: &str,
                         ext: &str,
                         kind: MediaKind,
                         fmt: &str,
                         hash: &str,
                         dt: Option<&str>,
                         cam: Option<&str>,
                         lens: Option<&str>| UpsertFileInput {
            storage_id: hot.id.clone(),
            rel_path: rel_path.into(),
            file_name: format!("{stem}{ext}"),
            file_stem: stem.into(),
            ext: ext.into(),
            byte_size: 1000,
            mtime_ns: 1000,
            ctime_ns: None,
            media_kind: kind,
            format: fmt.into(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: dt.map(|d| ExtractedMetadata {
                extractor: "native".into(),
                captured_at: Some(d.into()),
                camera_model: cam.map(String::from),
                lens_model: lens.map(String::from),
                ..Default::default()
            }),
        };

        let items = vec![
            // Pair 1: same directory (CR3 missing lens, JPG has lens -> backfill)
            make_item(
                "2026/2026_11_22/1M5A1060.CR3",
                "1M5A1060",
                ".cr3",
                MediaKind::Raw,
                "cr3",
                "h1",
                Some("2026-11-22T11:58:45"),
                Some("Canon EOS R5m2"),
                None,
            ),
            make_item(
                "2026/2026_11_22/1M5A1060.JPG",
                "1M5A1060",
                ".jpg",
                MediaKind::Image,
                "jpeg",
                "h2",
                Some("2026-11-22T11:58:45"),
                Some("Canon EOS R5m2"),
                Some("RF200-800mm F6.3-9 IS USM"),
            ),
            // Pair 2: legacy sibling RAW/ and JPEG/ directories
            make_item(
                "2015/08_10/RAW/IMG_0002.CR2",
                "IMG_0002",
                ".cr2",
                MediaKind::Raw,
                "cr2",
                "h3",
                Some("2015-08-10T09:00:00"),
                Some("Canon EOS 7D Mark II"),
                Some("EF100-400mm"),
            ),
            make_item(
                "2015/08_10/JPEG/IMG_0002.JPG",
                "IMG_0002",
                ".jpg",
                MediaKind::Image,
                "jpeg",
                "h4",
                Some("2015-08-10T09:00:00"),
                Some("Canon EOS 7D Mark II"),
                Some("EF100-400mm"),
            ),
            // Mismatch 1: different camera models -> must NOT pair
            make_item(
                "2026/2026_11_22/IMG_9999.CR3",
                "IMG_9999",
                ".cr3",
                MediaKind::Raw,
                "cr3",
                "h5",
                Some("2026-11-22T12:00:00"),
                Some("Canon EOS R5"),
                None,
            ),
            make_item(
                "2026/2026_11_22/IMG_9999.JPG",
                "IMG_9999",
                ".jpg",
                MediaKind::Image,
                "jpeg",
                "h6",
                Some("2026-11-22T12:00:00"),
                Some("Canon EOS R6"),
                None,
            ),
            // Mismatch 2: missing EXIF date on CRW -> must NOT pair
            make_item(
                "2004/2004_05_01/CRW_0010.CRW",
                "CRW_0010",
                ".crw",
                MediaKind::Raw,
                "crw",
                "h7",
                None,
                None,
                None,
            ),
            make_item(
                "2004/2004_05_01/CRW_0010.JPG",
                "CRW_0010",
                ".jpg",
                MediaKind::Image,
                "jpeg",
                "h8",
                Some("2004-05-01T10:00:00"),
                Some("Canon EOS 10D"),
                None,
            ),
        ];

        db.upsert_scanned_batch(&items, run1).unwrap();
        // In-batch pairing already merged Pair 1 (same dir) and Pair 2 (sibling RAW/JPEG)
        // while keeping the 2 mismatches separate: 8 files -> 6 logical assets immediately!
        let st_immediate = db.stats().unwrap();
        assert_eq!(st_immediate.total_present_files, 8);
        assert_eq!(st_immediate.total_contents, 8);
        assert_eq!(st_immediate.total_assets, 6);

        // Post-scan sweep is idempotent and reports 0 additional merges
        let rep = db.pair_raw_jpeg_assets(&hot.id).unwrap();
        assert_eq!(rep.pairs_merged, 0);
        assert_eq!(rep.ambiguous_skipped, 2);

        let st = db.stats().unwrap();
        assert_eq!(st.total_present_files, 8);
        assert_eq!(st.total_contents, 8); // RAW and JPEG remain distinct contents
        assert_eq!(st.total_assets, 6); // 8 - 2 merged = 6 logical assets

        // Verify lens backfill on Pair 1
        let pair1_rows = db
            .find(&FindFilter {
                lens: Some("RF200-800".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(pair1_rows.len(), 2);
        assert_eq!(pair1_rows[0].asset_id, pair1_rows[1].asset_id);

        // Idempotent second run
        let rep2 = db.pair_raw_jpeg_assets(&hot.id).unwrap();
        assert_eq!(rep2.pairs_merged, 0);
    }

    #[test]
    fn reapply_lens_aliases_supports_dry_run_apply_idempotency_and_revert() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("eagle", "Eagle NAS", "freebsd").unwrap();
        let nas = StorageConfig {
            id: "nas_backup_eagle".into(),
            root: PathBuf::from("/home/yoshi/Pictures"),
            media: MediaType::Hdd,
            tier: StorageTier::Backup,
            access_mode: AccessMode::ReadOnly,
            backup_mode: BackupMode::External,
            failure_domain: Some("nas-eagle".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&nas, "eagle", StorageStatus::Online)
            .unwrap();
        let run1 = db.start_scan_run(&nas.id, "incremental").unwrap();

        let items = vec![
            UpsertFileInput {
                storage_id: nas.id.clone(),
                rel_path: "2007/IMG_0001.CR2".into(),
                file_name: "IMG_0001.CR2".into(),
                file_stem: "IMG_0001".into(),
                ext: ".cr2".into(),
                byte_size: 10_000,
                mtime_ns: 100,
                ctime_ns: None,
                media_kind: MediaKind::Raw,
                format: "cr2".into(),
                role: FileRole::Backup,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: "aaa111".into(),
                partial_hash: None,
                metadata: Some(ExtractedMetadata {
                    extractor: "exiftool-stay-open".into(),
                    captured_at: Some("2007-05-01T10:00:00".into()),
                    camera_model: Some("Canon EOS 20D".into()),
                    lens_model_raw: Some("Unknown 100-400mm".into()),
                    lens_model: Some("Unknown 100-400mm".into()),
                    ..Default::default()
                }),
            },
            UpsertFileInput {
                storage_id: nas.id.clone(),
                rel_path: "2014/IMG_0002.CR2".into(),
                file_name: "IMG_0002.CR2".into(),
                file_stem: "IMG_0002".into(),
                ext: ".cr2".into(),
                byte_size: 20_000,
                mtime_ns: 200,
                ctime_ns: None,
                media_kind: MediaKind::Raw,
                format: "cr2".into(),
                role: FileRole::Backup,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: "bbb222".into(),
                partial_hash: None,
                metadata: Some(ExtractedMetadata {
                    extractor: "native".into(),
                    captured_at: Some("2014-06-01T10:00:00".into()),
                    camera_model: Some("Canon EOS 6D".into()),
                    lens_model_raw: Some("15-30mm".into()),
                    lens_model: Some("15-30mm".into()),
                    ..Default::default()
                }),
            },
        ];
        db.upsert_scanned_batch(&items, run1).unwrap();

        let public_ids_before: Vec<Option<String>> = db
            .find(&FindFilter::default())
            .unwrap()
            .into_iter()
            .map(|r| r.asset_public_id)
            .collect();

        let mut aliases = HashMap::new();
        aliases.insert(
            "Unknown 100-400mm".to_string(),
            "EF100-400mm f/4.5-5.6L IS USM".to_string(),
        );
        aliases.insert(
            "15-30mm".to_string(),
            "SIGMA 15-30mm F3.5-4.5 EX DG ASPHERICAL".to_string(),
        );

        // 1. Dry-run reports planned changes without mutating DB
        let dry = db.reapply_lens_aliases(&aliases, true).unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.assets_updated, 2);
        assert_eq!(dry.contents_updated, 2);
        assert_eq!(dry.changes.len(), 2);
        assert_eq!(
            db.find(&FindFilter {
                lens: Some("SIGMA 15-30mm".into()),
                ..Default::default()
            })
            .unwrap()
            .len(),
            0
        );

        // 2. Real apply updates both assets and content_metadata while preserving raw & public_id
        db.refresh_standard_summaries().unwrap();
        db.write_summary_cache("gear_history:default", &42).unwrap();
        let applied = db.reapply_lens_aliases(&aliases, false).unwrap();
        assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_some());
        assert!(db.read_summary_cache::<StorageCoverageReport>("coverage").unwrap().is_some());
        assert!(db.read_summary_cache::<StatsReport>("stats:default").unwrap().is_none());
        assert_eq!(db.read_summary_cache::<i64>("gear_history:default").unwrap(), None);
        assert!(!applied.dry_run);
        assert_eq!(applied.assets_updated, 2);
        assert_eq!(applied.contents_updated, 2);

        let public_ids_after: Vec<Option<String>> = db
            .find(&FindFilter::default())
            .unwrap()
            .into_iter()
            .map(|r| r.asset_public_id)
            .collect();
        assert_eq!(public_ids_before, public_ids_after);

        let sigma_rows = db
            .find(&FindFilter {
                lens: Some("SIGMA 15-30mm".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(sigma_rows.len(), 1);
        assert_eq!(
            sigma_rows[0].lens_model.as_deref(),
            Some("SIGMA 15-30mm F3.5-4.5 EX DG ASPHERICAL")
        );

        // Verify content_metadata preserves lens_model_raw and updates lens_model
        let (cm_raw, cm_norm): (String, String) = db
            .conn
            .query_row(
                "SELECT lens_model_raw, lens_model FROM content_metadata WHERE lens_model_raw = '15-30mm'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(cm_raw, "15-30mm");
        assert_eq!(cm_norm, "SIGMA 15-30mm F3.5-4.5 EX DG ASPHERICAL");

        // 3. Second run with same aliases is a no-op (idempotent)
        let again = db.reapply_lens_aliases(&aliases, false).unwrap();
        assert_eq!(again.assets_updated, 0);
        assert_eq!(again.contents_updated, 0);
        assert!(again.changes.is_empty());

        // 4. Removing an alias reverts lens_model back to lens_model_raw
        aliases.remove("15-30mm");
        let reverted = db.reapply_lens_aliases(&aliases, false).unwrap();
        assert_eq!(reverted.assets_updated, 1);
        assert_eq!(reverted.contents_updated, 1);
        assert_eq!(reverted.changes[0].raw_lens, "15-30mm");
        assert_eq!(
            reverted.changes[0].normalized_lens.as_deref(),
            Some("15-30mm")
        );
    }

    #[test]
    fn computes_yearly_stats_and_chronological_gear_history_ignoring_malformed_dates() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("eagle", "Eagle NAS", "freebsd").unwrap();
        let nas = StorageConfig {
            id: "nas_backup_eagle".into(),
            root: PathBuf::from("/home/yoshi/Pictures"),
            media: MediaType::Hdd,
            tier: StorageTier::Backup,
            access_mode: AccessMode::ReadOnly,
            backup_mode: BackupMode::External,
            failure_domain: Some("nas-eagle".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&nas, "eagle", StorageStatus::Online)
            .unwrap();
        let run1 = db.start_scan_run(&nas.id, "incremental").unwrap();

        let make = |rel: &str, hash: &str, dt: Option<&str>, cam: Option<&str>, lens: Option<&str>| {
            UpsertFileInput {
                storage_id: nas.id.clone(),
                rel_path: rel.into(),
                file_name: rel.into(),
                file_stem: rel.into(),
                ext: ".cr3".into(),
                byte_size: 1000,
                mtime_ns: 100,
                ctime_ns: None,
                media_kind: MediaKind::Raw,
                format: "cr3".into(),
                role: FileRole::Backup,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: hash.into(),
                partial_hash: None,
                metadata: Some(ExtractedMetadata {
                    extractor: "native".into(),
                    captured_at: dt.map(String::from),
                    camera_model: cam.map(String::from),
                    lens_model_raw: lens.map(String::from),
                    lens_model: lens.map(String::from),
                    ..Default::default()
                }),
            }
        };

        let items = vec![
            // 2004: EOS 10D (2 shots on 2 days)
            make(
                "2004/a.crw",
                "h1",
                Some("2004-05-06T09:00:00"),
                Some("Canon EOS 10D"),
                Some("EF100-400mm f/4.5-5.6L IS USM"),
            ),
            make(
                "2004/b.crw",
                "h2",
                Some("2004-09-19T12:00:00"),
                Some("Canon EOS 10D"),
                Some("EF100-400mm f/4.5-5.6L IS USM"),
            ),
            // 2025: EOS R5m2 (2 shots on 1 day + 1 shot on another day)
            make(
                "2025/c.cr3",
                "h3",
                Some("2025-01-10T08:00:00"),
                Some("Canon EOS R5m2"),
                Some("RF200-800mm F6.3-9 IS USM"),
            ),
            make(
                "2025/d.cr3",
                "h4",
                Some("2025-01-10T08:01:00"),
                Some("Canon EOS R5m2"),
                Some("RF200-800mm F6.3-9 IS USM"),
            ),
            make(
                "2025/e.cr3",
                "h5",
                Some("2025-11-20T15:00:00"),
                Some("Canon EOS R5m2"),
                Some("RF100-500mm F4.5-7.1 L IS USM"),
            ),
            // Malformed EXIF date 0000-00-00 on R5m2 must NOT pollute first_captured!
            make(
                "2025/bad.cr3",
                "h6",
                Some("0000-00-00T00:00:00"),
                Some("Canon EOS R5m2"),
                Some("RF200-800mm F6.3-9 IS USM"),
            ),
        ];
        db.upsert_scanned_batch(&items, run1).unwrap();

        let yearly = db.stats_by_year().unwrap();
        assert_eq!(yearly.len(), 3);
        assert_eq!(yearly[0].year, "2004");
        assert_eq!(yearly[0].assets, 2);
        assert_eq!(yearly[0].active_days, 2);
        assert_eq!(yearly[0].top_camera.as_deref(), Some("Canon EOS 10D"));

        assert_eq!(yearly[1].year, "2025");
        assert_eq!(yearly[1].assets, 3);
        assert_eq!(yearly[1].active_days, 2);
        assert_eq!(yearly[1].top_camera.as_deref(), Some("Canon EOS R5m2"));
        assert_eq!(
            yearly[1].top_lens.as_deref(),
            Some("RF200-800mm F6.3-9 IS USM")
        );

        assert_eq!(yearly[2].year, "(unknown)");
        assert_eq!(yearly[2].assets, 1);

        let gh = db.gear_history().unwrap();
        assert_eq!(gh.cameras.len(), 2);
        assert_eq!(gh.cameras[0].name, "Canon EOS 10D");
        assert_eq!(gh.cameras[0].first_captured.as_deref(), Some("2004-05-06"));
        assert_eq!(gh.cameras[0].last_captured.as_deref(), Some("2004-09-19"));
        assert_eq!(
            gh.cameras[0].top_partner.as_deref(),
            Some("EF100-400mm f/4.5-5.6L IS USM")
        );

        assert_eq!(gh.cameras[1].name, "Canon EOS R5m2");
        // Must ignore 0000-00-00 and start at 2025-01-10
        assert_eq!(gh.cameras[1].first_captured.as_deref(), Some("2025-01-10"));
        assert_eq!(gh.cameras[1].last_captured.as_deref(), Some("2025-11-20"));
        assert_eq!(gh.cameras[1].assets, 4);
        assert_eq!(gh.cameras[1].active_days, 2);
        assert_eq!(
            gh.cameras[1].top_partner.as_deref(),
            Some("RF200-800mm F6.3-9 IS USM")
        );

        assert_eq!(gh.lenses.len(), 3);
        assert_eq!(gh.lenses[0].name, "EF100-400mm f/4.5-5.6L IS USM");
        assert_eq!(gh.lenses[0].top_partner.as_deref(), Some("Canon EOS 10D"));
    }

    #[test]
    fn keyset_pagination_traverses_ties_and_nulls_without_duplicates_or_gaps() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("pc", "PC", "windows").unwrap();
        let st = StorageConfig {
            id: "ssd_hot".into(),
            root: PathBuf::from(r"G:\Photos"),
            media: MediaType::Nvme,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: None,
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&st, "pc", StorageStatus::Online).unwrap();
        let run1 = db.start_scan_run(&st.id, "incremental").unwrap();

        let make = |rel: &str, hash: &str, dt: Option<&str>| UpsertFileInput {
            storage_id: st.id.clone(),
            rel_path: rel.into(),
            file_name: rel.into(),
            file_stem: rel.into(),
            ext: ".jpg".into(),
            byte_size: 100,
            mtime_ns: 100,
            ctime_ns: None,
            media_kind: MediaKind::Image,
            format: "jpeg".into(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: dt.map(|d| ExtractedMetadata {
                extractor: "native".into(),
                captured_at: Some(d.into()),
                ..Default::default()
            }),
        };

        // 5 files: 2 burst ties at 2026-11-24, 1 older at 2025-01-01, 2 NULL timestamps
        let items = vec![
            make("burst_a.jpg", "h1", Some("2026-11-24T10:00:00")),
            make("burst_b.jpg", "h2", Some("2026-11-24T10:00:00")),
            make("older.jpg", "h3", Some("2025-01-01T08:00:00")),
            make("null_a.jpg", "h4", None),
            make("null_b.jpg", "h5", None),
        ];
        db.upsert_scanned_batch(&items, run1).unwrap();

        let mut collected = Vec::new();
        let mut cursor: Option<FindCursor> = None;
        let mut pages = 0;

        loop {
            let page = db
                .find_page(&FindFilter {
                    limit: Some(2),
                    cursor: cursor.clone(),
                    ..Default::default()
                })
                .unwrap();
            pages += 1;
            collected.extend(page.items.into_iter().map(|r| r.rel_path));
            if !page.has_more {
                assert!(page.next_cursor.is_none());
                break;
            }
            let raw_cursor = page.next_cursor.expect("has_more must return next_cursor");
            cursor = Some(FindCursor::decode(&raw_cursor).unwrap());
        }

        assert_eq!(pages, 3);
        assert_eq!(
            collected,
            vec![
                "burst_a.jpg",
                "burst_b.jpg",
                "older.jpg",
                "null_a.jpg",
                "null_b.jpg"
            ]
        );

        // Fail Closed cursor decoding validation
        assert!(FindCursor::decode("invalid").is_err());
        assert!(FindCursor::decode("v1:0:2026-11-24").is_err());
        assert!(FindCursor::decode("v1:-5:2026-11-24").is_err());
        assert!(FindCursor::decode("v1:1:bad\nctrl").is_err());
    }

    #[test]
    fn links_sidecars_to_parent_assets_without_inflating_asset_count() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("pc", "PC", "windows").unwrap();
        let st = StorageConfig {
            id: "ssd_hot".into(),
            root: PathBuf::from(r"G:\Photos"),
            media: MediaType::Nvme,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: None,
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&st, "pc", StorageStatus::Online).unwrap();
        let run1 = db.start_scan_run(&st.id, "incremental").unwrap();

        let make = |rel: &str,
                    name: &str,
                    stem: &str,
                    ext: &str,
                    kind: MediaKind,
                    fmt: &str,
                    role: FileRole,
                    hash: &str| UpsertFileInput {
            storage_id: st.id.clone(),
            rel_path: rel.into(),
            file_name: name.into(),
            file_stem: stem.into(),
            ext: ext.into(),
            byte_size: 100,
            mtime_ns: 100,
            ctime_ns: None,
            media_kind: kind,
            format: fmt.into(),
            role,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: if role == FileRole::Sidecar {
                None
            } else {
                Some(ExtractedMetadata {
                    extractor: "native".into(),
                    captured_at: Some("2026-11-24T10:00:00".into()),
                    camera_model: Some("Canon EOS R5m2".into()),
                    duration_ms: if kind == MediaKind::Video {
                        Some(12_340)
                    } else {
                        None
                    },
                    fps: if kind == MediaKind::Video {
                        Some(59.94)
                    } else {
                        None
                    },
                    ..Default::default()
                })
            },
        };

        // Sidecar ingested BEFORE its parent CR3 (tests post-scan link_sidecar_files)
        // plus double-extension `.CR3.xmp`, CRW `.THM`, a video, and an orphan `.xmp`.
        let items = vec![
            make(
                "2026/IMG_0001.xmp",
                "IMG_0001.xmp",
                "IMG_0001",
                ".xmp",
                MediaKind::Other,
                "xmp",
                FileRole::Sidecar,
                "s1",
            ),
            make(
                "2026/IMG_0001.CR3",
                "IMG_0001.CR3",
                "IMG_0001",
                ".cr3",
                MediaKind::Raw,
                "cr3",
                FileRole::Original,
                "r1",
            ),
            make(
                "2026/IMG_0001.CR3.xmp",
                "IMG_0001.CR3.xmp",
                "IMG_0001.CR3",
                ".xmp",
                MediaKind::Other,
                "xmp",
                FileRole::Sidecar,
                "s2",
            ),
            make(
                "2004/CRW_0010.CRW",
                "CRW_0010.CRW",
                "CRW_0010",
                ".crw",
                MediaKind::Raw,
                "crw",
                FileRole::Original,
                "r2",
            ),
            make(
                "2004/CRW_0010.THM",
                "CRW_0010.THM",
                "CRW_0010",
                ".thm",
                MediaKind::Other,
                "thm",
                FileRole::Sidecar,
                "s3",
            ),
            make(
                "2026/MVI_0001.MP4",
                "MVI_0001.MP4",
                "MVI_0001",
                ".mp4",
                MediaKind::Video,
                "mp4",
                FileRole::Original,
                "v1",
            ),
            make(
                "2026/ORPHAN.xmp",
                "ORPHAN.xmp",
                "ORPHAN",
                ".xmp",
                MediaKind::Other,
                "xmp",
                FileRole::Sidecar,
                "s4",
            ),
        ];
        db.upsert_scanned_batch(&items, run1).unwrap();

        // Sidecars must NEVER create standalone Assets: only CR3, CRW, MP4 = 3 logical assets
        let st_before = db.stats().unwrap();
        assert_eq!(st_before.total_assets, 3);
        assert_eq!(st_before.total_present_files, 7);

        // Post-scan link links IMG_0001.xmp (which arrived before CR3);
        // IMG_0001.CR3.xmp and CRW_0010.THM were already linked in-batch; ORPHAN.xmp stays NULL.
        db.refresh_standard_summaries().unwrap();
        db.write_summary_cache("stats:y=2026|c=|l=|se=0|x=", &42).unwrap();
        let link_rep = db.link_sidecar_files(&st.id).unwrap();
        assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_some());
        assert!(db.read_summary_cache::<StorageCoverageReport>("coverage").unwrap().is_some());
        assert_eq!(db.read_summary_cache::<i64>("stats:y=2026|c=|l=|se=0|x=").unwrap(), None);
        assert_eq!(link_rep.linked, 1);
        assert_eq!(link_rep.unmatched_or_ambiguous, 1);

        let cr3_aid: i64 = db
            .conn
            .query_row(
                "SELECT asset_id FROM files WHERE rel_path = '2026/IMG_0001.CR3'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let xmp1_aid: Option<i64> = db
            .conn
            .query_row(
                "SELECT asset_id FROM files WHERE rel_path = '2026/IMG_0001.xmp'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let xmp2_aid: Option<i64> = db
            .conn
            .query_row(
                "SELECT asset_id FROM files WHERE rel_path = '2026/IMG_0001.CR3.xmp'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let orphan_aid: Option<i64> = db
            .conn
            .query_row(
                "SELECT asset_id FROM files WHERE rel_path = '2026/ORPHAN.xmp'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(xmp1_aid, Some(cr3_aid));
        assert_eq!(xmp2_aid, Some(cr3_aid));
        assert_eq!(orphan_aid, None);

        // Video find row carries duration_ms & fps
        let videos = db
            .find(&FindFilter {
                format: Some("mp4".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(videos.len(), 1);
        assert_eq!(videos[0].duration_ms, Some(12_340));
        assert_eq!(videos[0].fps, Some(59.94));
    }

    #[test]
    fn stats_and_gear_history_split_extenders_counts_parent_and_extender() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("pc", "PC", "windows").unwrap();
        let st = StorageConfig {
            id: "ssd_hot".into(),
            root: PathBuf::from(r"G:\Photos"),
            media: MediaType::Nvme,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: None,
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&st, "pc", StorageStatus::Online).unwrap();
        let run1 = db.start_scan_run(&st.id, "incremental").unwrap();

        let make = |name: &str, hash: &str, captured: &str, cam: &str, lens: &str| UpsertFileInput {
            storage_id: st.id.clone(),
            rel_path: format!("2025/{name}"),
            file_name: name.into(),
            file_stem: name.trim_end_matches(".CR3").into(),
            ext: ".cr3".into(),
            byte_size: 1000,
            mtime_ns: 100,
            ctime_ns: None,
            media_kind: MediaKind::Raw,
            format: "cr3".into(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: Some(ExtractedMetadata {
                extractor: "native-cr3".into(),
                captured_at: Some(captured.into()),
                camera_model: Some(cam.into()),
                lens_model_raw: Some(lens.into()),
                lens_model: Some(lens.into()),
                ..Default::default()
            }),
        };

        let items = vec![
            // Same day (2025-05-01): bare RF100-500 + RF100-500 with RF1.4x (active_days should deduplicate to 1!)
            make(
                "IMG_1.CR3",
                "h1",
                "2025-05-01T10:00:00",
                "Canon EOS R5m2",
                "RF100-500mm F4.5-7.1 L IS USM",
            ),
            make(
                "IMG_2.CR3",
                "h2",
                "2025-05-01T11:00:00",
                "Canon EOS R5m2",
                "RF100-500mm F4.5-7.1 L IS USM + EXTENDER RF1.4x",
            ),
            // Next day: RF200-800 with RF1.4x
            make(
                "IMG_3.CR3",
                "h3",
                "2025-05-02T09:00:00",
                "Canon EOS R5",
                "RF200-800mm F6.3-9 IS USM + EXTENDER RF1.4x",
            ),
            // EF lens with shorthand +1.4x III
            make(
                "IMG_4.CR3",
                "h4",
                "2025-05-03T09:00:00",
                "Canon EOS 7D Mark II",
                "EF100-400mm f/4.5-5.6L IS II USM +1.4x III",
            ),
        ];
        db.upsert_scanned_batch(&items, run1).unwrap();

        // Default (non-split) keeps combined lens names distinct
        let plain = db.stats().unwrap();
        assert_eq!(plain.by_lens.len(), 4);

        // Split mode credits both parent lens and extender
        let split = db.stats_with_options(true).unwrap();
        let count_of = |label: &str| {
            split
                .by_lens
                .iter()
                .find(|b| b.label == label)
                .map(|b| b.count)
                .unwrap_or(0)
        };
        assert_eq!(count_of("RF100-500mm F4.5-7.1 L IS USM"), 2);
        assert_eq!(count_of("EXTENDER RF1.4x"), 2);
        assert_eq!(count_of("RF200-800mm F6.3-9 IS USM"), 1);
        assert_eq!(count_of("EF100-400mm f/4.5-5.6L IS II USM"), 1);
        assert_eq!(count_of("EXTENDER EF1.4x III"), 1);

        // Year stats picks merged parent lens as top_lens for 2025
        let yearly = db.stats_by_year_with_options(true).unwrap();
        assert_eq!(yearly.len(), 1);
        assert_eq!(
            yearly[0].top_lens.as_deref(),
            Some("RF100-500mm F4.5-7.1 L IS USM")
        );

        // Gear history deduplicates active_days for RF100-500 (still 1 day, not 2!)
        // and spans EXTENDER RF1.4x across both days (2025-05-01..2025-05-02, 2 days)
        let gh = db.gear_history_with_options(true).unwrap();
        let rf100 = gh
            .lenses
            .iter()
            .find(|l| l.name == "RF100-500mm F4.5-7.1 L IS USM")
            .unwrap();
        assert_eq!(rf100.assets, 2);
        assert_eq!(rf100.active_days, 1);
        assert_eq!(rf100.top_partner.as_deref(), Some("Canon EOS R5m2"));

        let ext14 = gh
            .lenses
            .iter()
            .find(|l| l.name == "EXTENDER RF1.4x")
            .unwrap();
        assert_eq!(ext14.assets, 2);
        assert_eq!(ext14.active_days, 2);
        assert_eq!(ext14.first_captured.as_deref(), Some("2025-05-01"));
        assert_eq!(ext14.last_captured.as_deref(), Some("2025-05-02"));
    }

    #[test]
    fn sidecar_parent_lookup_uses_storage_presence_stem_index() {
        let db = Database::open_in_memory().unwrap();
        let mut stmt = db
            .conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT asset_id, rel_path
                 FROM files
                 WHERE file_stem IN (?1, ?2, ?3)
                   AND storage_id = ?4
                   AND presence = 'present'
                   AND role != 'sidecar'
                   AND asset_id IS NOT NULL",
            )
            .unwrap();
        let details: Vec<String> = stmt
            .query_map(params!["IMG_0001", "IMG_0001", "img_0001", "nas"], |r| {
                r.get::<_, String>(3)
            })
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let plan = details.join("\n");
        assert!(
            plan.contains("idx_files_storage_presence_stem"),
            "expected idx_files_storage_presence_stem in query plan, got:\n{plan}"
        );
    }

    #[test]
    fn find_duplicates_protects_backups_and_detects_managed_and_internal_duplicates() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("pc", "PC", "windows").unwrap();
        let hot = StorageConfig {
            id: "ssd_hot".into(),
            root: PathBuf::from(r"G:\Photos"),
            media: MediaType::Nvme,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("pc-nvme".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        let nas = StorageConfig {
            id: "nas_backup".into(),
            root: PathBuf::from(r"\\eagle\photos"),
            media: MediaType::Nas,
            tier: StorageTier::Backup,
            access_mode: AccessMode::ReadOnly,
            backup_mode: BackupMode::External,
            failure_domain: Some("nas-eagle".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&hot, "pc", StorageStatus::Online).unwrap();
        db.upsert_storage(&nas, "pc", StorageStatus::Online).unwrap();
        let run_hot = db.start_scan_run(&hot.id, "incremental").unwrap();
        let run_nas = db.start_scan_run(&nas.id, "incremental").unwrap();

        let make = |sid: &str, rel: &str, hash: &str, size: u64, role: FileRole| UpsertFileInput {
            storage_id: sid.into(),
            rel_path: rel.into(),
            file_name: rel.rsplit('/').next().unwrap_or(rel).into(),
            file_stem: "IMG".into(),
            ext: if role == FileRole::Sidecar {
                ".xmp".into()
            } else {
                ".cr3".into()
            },
            byte_size: size,
            mtime_ns: 100,
            ctime_ns: None,
            media_kind: if role == FileRole::Sidecar {
                MediaKind::Other
            } else {
                MediaKind::Raw
            },
            format: if role == FileRole::Sidecar {
                "xmp".into()
            } else {
                "cr3".into()
            },
            role,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: None,
        };

        // 1) Intentional Hot + Backup pair (hash_backup_ok): MUST NEVER be flagged as duplicate
        // 2) Managed duplicate (hash_managed_dup): 2 copies on ssd_hot (50 MB each)
        // 3) Backup-internal duplicate (hash_nas_dup): 2 copies inside read-only nas_backup (20 MB each)
        // 4) Sidecar duplicate (hash_xmp_dup): excluded by default
        db.upsert_scanned_batch(
            &[
                make("ssd_hot", "2026/IMG_OK.CR3", "hash_backup_ok", 10_000, FileRole::Original),
                make("ssd_hot", "2026/IMG_DUP.CR3", "hash_managed_dup", 50_000, FileRole::Original),
                make("ssd_hot", "2026/work/IMG_DUP_copy.CR3", "hash_managed_dup", 50_000, FileRole::Original),
                make("ssd_hot", "2026/a.xmp", "hash_xmp_dup", 500, FileRole::Sidecar),
                make("ssd_hot", "2026/b.xmp", "hash_xmp_dup", 500, FileRole::Sidecar),
            ],
            run_hot,
        )
        .unwrap();
        db.upsert_scanned_batch(
            &[
                make("nas_backup", "2026/IMG_OK.CR3", "hash_backup_ok", 10_000, FileRole::Backup),
                make("nas_backup", "2012/A.CR3", "hash_nas_dup", 20_000, FileRole::Backup),
                make("nas_backup", "2012/A_1.CR3", "hash_nas_dup", 20_000, FileRole::Backup),
            ],
            run_nas,
        )
        .unwrap();

        // Default: only actionable managed duplicate (hash_managed_dup) is returned
        let default_rep = db.find_duplicates(&DuplicateFilter::default()).unwrap();
        assert_eq!(default_rep.total_groups, 1);
        assert_eq!(default_rep.actionable_groups, 1);
        assert_eq!(default_rep.protected_only_groups, 0);
        assert_eq!(default_rep.reclaimable_bytes, 50_000);
        assert_eq!(default_rep.groups[0].hash_hex, "hash_managed_dup");
        assert_eq!(default_rep.groups[0].files[0].recommendation, "keep");
        assert_eq!(default_rep.groups[0].files[0].rel_path, "2026/IMG_DUP.CR3");
        assert_eq!(default_rep.groups[0].files[1].recommendation, "duplicate");

        // include_backups = true: ALSO shows backup-internal dup as protected (reclaimable_bytes unchanged!),
        // and STILL never flags intentional Hot + Backup pair (hash_backup_ok).
        let with_bak = db
            .find_duplicates(&DuplicateFilter {
                include_backups: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(with_bak.total_groups, 2);
        assert_eq!(with_bak.actionable_groups, 1);
        assert_eq!(with_bak.protected_only_groups, 1);
        assert_eq!(with_bak.reclaimable_bytes, 50_000);
        assert_eq!(with_bak.total_redundant_bytes, 70_000);
        let nas_grp = with_bak
            .groups
            .iter()
            .find(|g| g.hash_hex == "hash_nas_dup")
            .unwrap();
        assert_eq!(nas_grp.reclaimable_bytes, 0);
        assert!(nas_grp.files.iter().all(|f| f.protected && f.recommendation == "protected"));
        assert!(!with_bak.groups.iter().any(|g| g.hash_hex == "hash_backup_ok"));

        // include_sidecars = true picks up sidecar dup as well
        let with_sidecar = db
            .find_duplicates(&DuplicateFilter {
                include_sidecars: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(with_sidecar.total_groups, 2);
    }

    #[test]
    fn find_filters_by_focal_iso_aperture_path_asset_unbacked_and_resolves_companions() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("pc", "PC", "windows").unwrap();
        let hot = StorageConfig {
            id: "ssd_hot".into(),
            root: PathBuf::from(r"G:\Photos"),
            media: MediaType::Nvme,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: None,
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        let nas = StorageConfig {
            id: "nas_bak".into(),
            root: PathBuf::from(r"\\eagle\photos"),
            media: MediaType::Nas,
            tier: StorageTier::Backup,
            access_mode: AccessMode::ReadOnly,
            backup_mode: BackupMode::External,
            failure_domain: None,
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&hot, "pc", StorageStatus::Online).unwrap();
        db.upsert_storage(&nas, "pc", StorageStatus::Online).unwrap();
        let run_h = db.start_scan_run(&hot.id, "incremental").unwrap();
        let run_n = db.start_scan_run(&nas.id, "incremental").unwrap();

        let mk = |sid: &str,
                  rel: &str,
                  ext: &str,
                  kind: MediaKind,
                  fmt: &str,
                  role: FileRole,
                  hash: &str,
                  fl: Option<f64>,
                  fnum: Option<f64>,
                  iso: Option<i64>| UpsertFileInput {
            storage_id: sid.into(),
            rel_path: rel.into(),
            file_name: rel.rsplit('/').next().unwrap().into(),
            file_stem: rel
                .rsplit('/')
                .next()
                .unwrap()
                .split('.')
                .next()
                .unwrap()
                .into(),
            ext: ext.into(),
            byte_size: 1024,
            mtime_ns: 100,
            ctime_ns: None,
            media_kind: kind,
            format: fmt.into(),
            role,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: if role == FileRole::Sidecar {
                None
            } else {
                Some(ExtractedMetadata {
                    extractor: "native-cr3".into(),
                    captured_at: Some("2025-11-03T10:00:00".into()),
                    camera_model: Some("Canon EOS R5m2".into()),
                    lens_model: Some("RF200-800mm F6.3-9 IS USM".into()),
                    focal_length_mm: fl,
                    f_number: fnum,
                    iso,
                    ..Default::default()
                })
            },
        };

        db.upsert_scanned_batch(
            &[
                mk(
                    "ssd_hot",
                    "2025/2025_11_03/IMG_1.CR3",
                    ".cr3",
                    MediaKind::Raw,
                    "cr3",
                    FileRole::Original,
                    "h_cr3",
                    Some(800.0),
                    Some(9.0),
                    Some(6400),
                ),
                mk(
                    "ssd_hot",
                    "2025/2025_11_03/IMG_1.JPG",
                    ".jpg",
                    MediaKind::Image,
                    "jpeg",
                    FileRole::Original,
                    "h_jpg",
                    Some(800.0),
                    Some(9.0),
                    Some(6400),
                ),
                mk(
                    "ssd_hot",
                    "2025/2025_11_03/IMG_1.xmp",
                    ".xmp",
                    MediaKind::Other,
                    "xmp",
                    FileRole::Sidecar,
                    "h_xmp",
                    None,
                    None,
                    None,
                ),
                mk(
                    "ssd_hot",
                    "2025/2025_11_03/IMG_2.JPG",
                    ".jpg",
                    MediaKind::Image,
                    "jpeg",
                    FileRole::Original,
                    "h_wide",
                    Some(35.0),
                    Some(1.8),
                    Some(100),
                ),
            ],
            run_h,
        )
        .unwrap();
        // Back up only IMG_1.CR3 to NAS; IMG_1.JPG and IMG_2.JPG remain unbacked
        db.upsert_scanned_batch(
            &[mk(
                "nas_bak",
                "2025/2025_11_03/IMG_1.CR3",
                ".cr3",
                MediaKind::Raw,
                "cr3",
                FileRole::Backup,
                "h_cr3",
                Some(800.0),
                Some(9.0),
                Some(6400),
            )],
            run_n,
        )
        .unwrap();

        // Filter by focal >= 500, iso >= 3200, format = jpeg -> matches only IMG_1.JPG
        let matched = db
            .find(&FindFilter {
                format: Some("jpeg".into()),
                min_focal_mm: Some(500.0),
                min_iso: Some(3200),
                path_contains: Some("2025_11_03".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].rel_path, "2025/2025_11_03/IMG_1.JPG");

        // Resolve companions for IMG_1.JPG -> pulls CR3 (hot + nas), JPG (hot), and XMP sidecar!
        let comps = db.resolve_copy_candidates(&matched, true).unwrap();
        assert!(comps.iter().any(|c| c.rel_path.ends_with("IMG_1.CR3") && c.storage_id == "ssd_hot"));
        assert!(comps.iter().any(|c| c.rel_path.ends_with("IMG_1.JPG")));
        assert!(comps.iter().any(|c| c.rel_path.ends_with("IMG_1.xmp") && c.role == "sidecar"));

        // Unbacked filter excludes IMG_1.CR3 (backed up) and returns unbacked files
        let unbacked = db
            .find(&FindFilter {
                unbacked_only: true,
                ..Default::default()
            })
            .unwrap();
        assert!(!unbacked.iter().any(|r| r.rel_path.ends_with("IMG_1.CR3")));
        assert!(unbacked.iter().any(|r| r.rel_path.ends_with("IMG_2.JPG")));

        // `--on` / `--not-on` storage presence filters
        let on_nas = db
            .find(&FindFilter {
                storage_id: Some("ssd_hot".into()),
                on_storages: vec!["nas_bak".into()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(on_nas.len(), 1);
        assert_eq!(on_nas[0].rel_path, "2025/2025_11_03/IMG_1.CR3");

        let not_on_nas = db
            .find(&FindFilter {
                storage_id: Some("ssd_hot".into()),
                not_on_storages: vec!["nas_bak".into()],
                ..Default::default()
            })
            .unwrap();
        assert!(!not_on_nas.iter().any(|r| r.rel_path.ends_with("IMG_1.CR3")));
        assert!(not_on_nas.iter().any(|r| r.rel_path.ends_with("IMG_1.JPG")));
        assert!(not_on_nas.iter().any(|r| r.rel_path.ends_with("IMG_2.JPG")));

        // `--path /2025/` with leading slash anchors to root-relative prefix cleanly
        let leading_slash = db
            .find(&FindFilter {
                path_contains: Some("/2025/".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(!leading_slash.is_empty());

        // `--added-since` / `--updated-since` filters
        let recent_added = db
            .find(&FindFilter {
                added_since: Some("2000-01-01T00:00:00+00:00".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(!recent_added.is_empty());
        let future_added = db
            .find(&FindFilter {
                added_since: Some("2999-01-01T00:00:00+00:00".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(future_added.is_empty());
        let future_updated = db
            .find(&FindFilter {
                updated_since: Some("2999-01-01T00:00:00+00:00".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(future_updated.is_empty());

        // `--file-id` exact match filter
        let fid_target = recent_added[0].file_id;
        let by_fid = db
            .find(&FindFilter {
                file_id: Some(fid_target),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(by_fid.len(), 1);
        assert_eq!(by_fid[0].file_id, fid_target);

        // Wide aperture filter (max_f_number = 2.0)
        let wide = db
            .find(&FindFilter {
                max_f_number: Some(2.0),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(wide.len(), 1);
        assert_eq!(wide[0].rel_path, "2025/2025_11_03/IMG_2.JPG");

        // Filtered stats & focal distribution
        let f_filter = StatsFilter {
            year: Some("2025".into()),
            camera: Some("R5m2".into()),
            ..Default::default()
        };
        let f_stats = db.stats_filtered(&f_filter).unwrap();
        assert_eq!(f_stats.total_assets, 2);

        let f_dist = db.focal_distribution(&f_filter).unwrap();
        assert_eq!(f_dist.total_with_focal, 2);
        assert_eq!(f_dist.min_mm, Some(35.0));
        assert_eq!(f_dist.max_mm, Some(800.0));
        assert!(f_dist.buckets.iter().any(|b| b.label == "601-800mm" && b.count == 1));
        assert!(f_dist.buckets.iter().any(|b| b.label == "24-35mm" && b.count == 1));
        assert!(f_dist.top_exact_mm.iter().any(|e| e.focal_mm == 800 && e.count == 1));
        // Full-frame R5m2 has 0 non-FF conversions
        let eq = f_dist.equiv_35mm.as_ref().unwrap();
        assert_eq!(eq.resolved_count, 2);
        assert_eq!(eq.converted_non_ff_count, 0);
        assert_eq!(eq.unresolved_count, 0);
    }

    #[test]
    fn focal_distribution_computes_35mm_equivalent_for_non_full_frame_cameras() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("h1", "Host", "windows").unwrap();
        let st = StorageConfig {
            id: "ssd_hot".into(),
            root: PathBuf::from(r"G:\Photos"),
            media: MediaType::Ssd,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: None,
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&st, "h1", StorageStatus::Online).unwrap();
        let run = db.start_scan_run("ssd_hot", "full").unwrap();

        let mk_cam = |name: &str, hash: &str, cam: &str, focal: f64, f35: Option<f64>| UpsertFileInput {
            storage_id: "ssd_hot".into(),
            rel_path: format!("2025/{name}"),
            file_name: name.into(),
            file_stem: name.trim_end_matches(".JPG").into(),
            ext: ".jpg".into(),
            byte_size: 1000,
            mtime_ns: 1,
            ctime_ns: None,
            media_kind: MediaKind::Image,
            format: "jpeg".into(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: Some(ExtractedMetadata {
                extractor: "native".into(),
                captured_at: Some("2025-11-03T10:00:00".into()),
                camera_model: Some(cam.into()),
                focal_length_mm: Some(focal),
                focal_length_35mm: f35,
                ..Default::default()
            }),
        };

        db.upsert_scanned_batch(
            &[
                // Canon APS-C 1.6x: 500mm -> 800mm eq (no EXIF 35mm)
                mk_cam("A1.JPG", "h1", "Canon EOS R7", 500.0, None),
                // Canon APS-C 1.6x: 800mm -> 1280mm eq (bucket > 1200mm)
                mk_cam("A2.JPG", "h2", "Canon EOS R7", 800.0, None),
                // Canon Full Frame 1.0x: 500mm -> 500mm eq
                mk_cam("A3.JPG", "h3", "Canon EOS R5m2", 500.0, None),
                // Compact with EXIF 35mm: 55.2mm -> 420mm eq
                mk_cam("A4.JPG", "h4", "DMC-FZ1", 55.2, Some(420.0)),
                // Unknown camera without EXIF 35mm -> unresolved by default
                mk_cam("A5.JPG", "h5", "MysteryCam X1", 10.0, None),
            ],
            run,
        )
        .unwrap();

        let dist = db.focal_distribution(&StatsFilter::default()).unwrap();
        assert_eq!(dist.total_with_focal, 5);
        let eq = dist.equiv_35mm.as_ref().unwrap();
        assert_eq!(eq.resolved_count, 4);
        assert_eq!(eq.converted_non_ff_count, 3); // 2 R7 + 1 DMC-FZ1
        assert_eq!(eq.exif_35mm_count, 1);
        assert_eq!(eq.crop_calculated_count, 3);
        assert_eq!(eq.unresolved_count, 1);
        assert_eq!(eq.unresolved_cameras, vec!["MysteryCam X1".to_string()]);
        assert_eq!(eq.min_mm, Some(420.0));
        assert_eq!(eq.max_mm, Some(1280.0));
        assert!(eq.buckets.iter().any(|b| b.label == "> 1200mm" && b.count == 1));
        assert!(eq.buckets.iter().any(|b| b.label == "601-800mm" && b.count == 1));
        assert!(eq
            .applied_crop_factors
            .iter()
            .any(|c| c.camera == "Canon EOS R7" && (c.crop_factor - 1.6).abs() < 0.01 && c.count == 2));

        // With custom crop factor override for MysteryCam X1 (3.5x -> 35mm eq)
        let mut custom = HashMap::new();
        custom.insert("MysteryCam X1".to_string(), 3.5);
        let dist2 = db
            .focal_distribution_with_crops(&StatsFilter::default(), &custom)
            .unwrap();
        let eq2 = dist2.equiv_35mm.as_ref().unwrap();
        assert_eq!(eq2.resolved_count, 5);
        assert_eq!(eq2.unresolved_count, 0);
        assert_eq!(eq2.min_mm, Some(35.0));
    }

    #[test]
    fn links_retouched_jpegs_safely_with_fail_closed_guards() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("h1", "Host", "windows").unwrap();
        let hot = StorageConfig {
            id: "ssd_hot".into(),
            root: PathBuf::from(r"G:\Photos"),
            media: MediaType::Ssd,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: None,
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        let nas = StorageConfig {
            id: "nas_bak".into(),
            root: PathBuf::from(r"\\eagle\photos"),
            media: MediaType::Nas,
            tier: StorageTier::Backup,
            access_mode: AccessMode::ReadOnly,
            backup_mode: BackupMode::External,
            failure_domain: Some("eagle".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&hot, "h1", StorageStatus::Online).unwrap();
        db.upsert_storage(&nas, "h1", StorageStatus::Offline).unwrap();
        let run_h = db.start_scan_run("ssd_hot", "full").unwrap();
        let run_n = db.start_scan_run("nas_bak", "full").unwrap();

        #[allow(clippy::too_many_arguments)]
        let mk = |sid: &str,
                  rel: &str,
                  ext: &str,
                  mk_kind: MediaKind,
                  fmt: &str,
                  role: FileRole,
                  hash: &str,
                  ts: &str,
                  subsec: Option<&str>,
                  cam: Option<&str>,
                  serial: Option<&str>,
                  w: Option<i64>,
                  h: Option<i64>| UpsertFileInput {
            storage_id: sid.into(),
            rel_path: rel.into(),
            file_name: rel.rsplit('/').next().unwrap().into(),
            file_stem: rel
                .rsplit('/')
                .next()
                .unwrap()
                .rsplit_once('.')
                .unwrap()
                .0
                .into(),
            ext: ext.into(),
            byte_size: 2000,
            mtime_ns: 1,
            ctime_ns: None,
            media_kind: mk_kind,
            format: fmt.into(),
            role,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: Some(ExtractedMetadata {
                extractor: "native".into(),
                captured_at: Some(ts.into()),
                captured_subsec: subsec.map(String::from),
                camera_model: cam.map(String::from),
                camera_serial: serial.map(String::from),
                width: w,
                height: h,
                ..Default::default()
            }),
        };

        // Originals on NAS (offline backup!)
        db.upsert_scanned_batch(
            &[
                // 1. Single RAW shot with leading-zero serial
                mk(
                    "nas_bak",
                    "2025/2025_11_03/1M5A1060.CR3",
                    ".cr3",
                    MediaKind::Raw,
                    "cr3",
                    FileRole::Backup,
                    "h_raw1",
                    "2025-11-03T10:00:01",
                    Some("20"),
                    Some("Canon EOS R5m2"),
                    Some("0310112080"),
                    Some(8192),
                    Some(5464),
                ),
                // 2. Burst of 2 RAWs in the same second (different subsec)
                mk(
                    "nas_bak",
                    "2025/2025_11_03/1M5A1061.CR3",
                    ".cr3",
                    MediaKind::Raw,
                    "cr3",
                    FileRole::Backup,
                    "h_raw2a",
                    "2025-11-03T10:00:05",
                    Some("10"),
                    Some("Canon EOS R5m2"),
                    None,
                    Some(8192),
                    Some(5464),
                ),
                mk(
                    "nas_bak",
                    "2025/2025_11_03/1M5A1062.CR3",
                    ".cr3",
                    MediaKind::Raw,
                    "cr3",
                    FileRole::Backup,
                    "h_raw2b",
                    "2025-11-03T10:00:05",
                    Some("45"),
                    Some("Canon EOS R5m2"),
                    None,
                    Some(8192),
                    Some(5464),
                ),
                // 3. Old 2003 burst of 2 RAWs without subsec
                mk(
                    "nas_bak",
                    "2003/CRW_6525.CRW",
                    ".crw",
                    MediaKind::Raw,
                    "crw",
                    FileRole::Backup,
                    "h_raw3a",
                    "2003-12-07T14:15:06",
                    None,
                    Some("Canon EOS 10D"),
                    None,
                    None,
                    None,
                ),
                mk(
                    "nas_bak",
                    "2003/CRW_6526.CRW",
                    ".crw",
                    MediaKind::Raw,
                    "crw",
                    FileRole::Backup,
                    "h_raw3b",
                    "2003-12-07T14:15:06",
                    None,
                    Some("Canon EOS 10D"),
                    None,
                    None,
                    None,
                ),
                // 4. JPEG-only original (no RAW)
                mk(
                    "nas_bak",
                    "2004/IMG_9011.JPG",
                    ".jpg",
                    MediaKind::Image,
                    "jpeg",
                    FileRole::Backup,
                    "h_jpg_orig",
                    "2004-11-12T21:27:45",
                    None,
                    Some("Canon EOS 20D"),
                    None,
                    Some(3504),
                    Some(2336),
                ),
            ],
            run_n,
        )
        .unwrap();

        // Retouched JPEGs on Windows SSD Hot
        db.upsert_scanned_batch(
            &[
                // A. Lightroom export of 1M5A1060 with stripped leading zero in serial & suffix -Edit
                mk(
                    "ssd_hot",
                    "export/1M5A1060-Edit.jpg",
                    ".jpg",
                    MediaKind::Image,
                    "jpeg",
                    FileRole::Original,
                    "h_exp1",
                    "2025-11-03T10:00:01",
                    Some("2"),
                    Some("Canon EOS R5m2"),
                    Some("310112080"),
                    Some(4096),
                    Some(2732),
                ),
                // B. EXIF-stripped (no camera/subsec) renamed wallpaper of 1M5A1060 -> timestamp_unique!
                mk(
                    "ssd_hot",
                    "wallpaper/blue_impulse_4k.jpg",
                    ".jpg",
                    MediaKind::Image,
                    "jpeg",
                    FileRole::Original,
                    "h_exp1_wp",
                    "2025-11-03T10:00:01",
                    None,
                    None,
                    None,
                    Some(3840),
                    Some(2160),
                ),
                // C. Renamed burst export disambiguated by subsec='45' -> links to 1M5A1062!
                mk(
                    "ssd_hot",
                    "export/f15_afterburner.jpg",
                    ".jpg",
                    MediaKind::Image,
                    "jpeg",
                    FileRole::Original,
                    "h_exp2b",
                    "2025-11-03T10:00:05",
                    Some("45"),
                    Some("Canon EOS R5m2"),
                    None,
                    Some(2048),
                    Some(1365),
                ),
                // D. Different camera at same second -> MUST NOT link!
                mk(
                    "ssd_hot",
                    "download/other_cam.jpg",
                    ".jpg",
                    MediaKind::Image,
                    "jpeg",
                    FileRole::Original,
                    "h_other_cam",
                    "2025-11-03T10:00:01",
                    None,
                    Some("NIKON D3"),
                    None,
                    Some(2000),
                    Some(1333),
                ),
                // E. Different subsec at same second -> MUST NOT link!
                mk(
                    "ssd_hot",
                    "2025/2025_11_03/1M5A1099.JPG",
                    ".jpg",
                    MediaKind::Image,
                    "jpeg",
                    FileRole::Original,
                    "h_diff_sub",
                    "2025-11-03T10:00:01",
                    Some("88"),
                    Some("Canon EOS R5m2"),
                    None,
                    Some(8192),
                    Some(5464),
                ),
                // F. Genuinely ambiguous 2003 burst wallpaper (no subsec, renamed) -> ambiguous_skipped!
                mk(
                    "ssd_hot",
                    "wallpaper/BlueImpuls_5.jpg",
                    ".jpg",
                    MediaKind::Image,
                    "jpeg",
                    FileRole::Original,
                    "h_ambig",
                    "2003-12-07T14:15:06",
                    None,
                    Some("Canon EOS 10D"),
                    None,
                    Some(1280),
                    Some(1024),
                ),
                // G. JPEG-only retouched small copy -> links to 2004/IMG_9011.JPG!
                mk(
                    "ssd_hot",
                    "2004/retouched/IMG_9011_web.jpg",
                    ".jpg",
                    MediaKind::Image,
                    "jpeg",
                    FileRole::Original,
                    "h_j2j",
                    "2004-11-12T21:27:45",
                    None,
                    Some("Canon EOS 20D"),
                    None,
                    Some(1200),
                    Some(800),
                ),
                // H. High-speed burst neighbor with identical timestamp+subsec but different DCF frame number
                // (1M5A1063.JPG vs 1M5A1060.CR3) -> MUST NOT link!
                mk(
                    "ssd_hot",
                    "2025/2025_11_03/1M5A1063.JPG",
                    ".jpg",
                    MediaKind::Image,
                    "jpeg",
                    FileRole::Original,
                    "h_burst_neighbor",
                    "2025-11-03T10:00:01",
                    Some("20"),
                    Some("Canon EOS R5m2"),
                    Some("0310112080"),
                    Some(8192),
                    Some(5464),
                ),
            ],
            run_h,
        )
        .unwrap();

        let assets_before = db.status().unwrap().total_assets;

        // Dry-run must NOT mutate DB
        let dry = db
            .link_derivative_jpegs(&DerivativeLinkOptions {
                dry_run: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(dry.linked_assets, 4); // A, B, C, G
        assert_eq!(dry.ambiguous_skipped, 1); // F
        assert_eq!(db.status().unwrap().total_assets, assets_before);

        // path_contains narrows candidate derivatives while still finding targets across all paths
        let first_path = dry.matches[0].derivative_path.clone();
        let filtered = db
            .link_derivative_jpegs(&DerivativeLinkOptions {
                dry_run: true,
                path_contains: Some(first_path.to_ascii_uppercase()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(filtered.linked_assets, 1);
        assert_eq!(filtered.matches[0].derivative_path, first_path);

        // Regression: an operation_journal entry referencing a derivative asset_id must be re-pointed
        // to target_asset_id instead of failing with SQLite FOREIGN KEY constraint error (787).
        let first_match = dry.matches[0].clone();
        let jid = db
            .insert_journal_entry(&JournalEntryInput {
                op_group_id: "g-deriv".into(),
                op_type: "backup".into(),
                state: "committed".into(),
                host_id: Some("h1".into()),
                asset_id: Some(first_match.derivative_asset_id),
                file_id: None,
                src_storage_id: Some("ssd_hot".into()),
                src_rel_path: Some(first_match.derivative_path.clone()),
                dst_storage_id: Some("nas_bak".into()),
                dst_rel_path: Some(first_match.derivative_path.clone()),
                expected_algo: None,
                expected_hash: None,
                actual_hash: None,
                byte_size: None,
                error_message: None,
            })
            .unwrap();

        // Apply
        let applied = db
            .link_derivative_jpegs(&DerivativeLinkOptions::default())
            .unwrap();
        assert_eq!(applied.linked_assets, 4);
        assert_eq!(applied.ambiguous_skipped, 1);
        assert_eq!(db.status().unwrap().total_assets, assets_before - 4);

        let jrow = db
            .list_journal_entries(&JournalFilter::default())
            .unwrap()
            .into_iter()
            .find(|r| r.id == jid)
            .unwrap();
        assert_eq!(jrow.asset_id, Some(first_match.target_asset_id));

        // Verify role='exported' query returns exactly the 4 linked derivatives
        let exported = db
            .find(&FindFilter {
                role: Some("exported".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(exported.len(), 4);

        // Verify 1M5A1060 Asset now holds CR3 + 1M5A1060-Edit.jpg + blue_impulse_4k.jpg
        let raw1 = db
            .find(&FindFilter {
                path_contains: Some("1M5A1060.CR3".into()),
                ..Default::default()
            })
            .unwrap();
        let raw1_aid = raw1[0].asset_id.unwrap();
        let asset_files = db
            .find(&FindFilter {
                asset_id: Some(raw1_aid),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(asset_files.len(), 3);
        assert!(asset_files.iter().any(|f| f.rel_path == "export/1M5A1060-Edit.jpg" && f.role == "exported"));
        assert!(asset_files.iter().any(|f| f.rel_path == "wallpaper/blue_impulse_4k.jpg" && f.role == "exported"));

        // Verify idempotency: running again links 0 new assets
        let second = db
            .link_derivative_jpegs(&DerivativeLinkOptions::default())
            .unwrap();
        assert_eq!(second.linked_assets, 0);
    }

    #[test]
    fn operation_journal_lifecycle_and_verify_candidates_work() {
        let mut db = Database::open_in_memory().unwrap();
        assert_eq!(db.status().unwrap().schema_version, 10);

        db.upsert_host("h1", "Host", "windows").unwrap();
        let hot = StorageConfig {
            id: "ssd_hot".into(),
            root: PathBuf::from(r"G:\Photos"),
            media: MediaType::Ssd,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: None,
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        let nas = StorageConfig {
            id: "nas_bak".into(),
            root: PathBuf::from(r"\\eagle\photos"),
            media: MediaType::Nas,
            tier: StorageTier::Backup,
            access_mode: AccessMode::ReadOnly,
            backup_mode: BackupMode::External,
            failure_domain: Some("eagle".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&hot, "h1", StorageStatus::Online).unwrap();
        db.upsert_storage(&nas, "h1", StorageStatus::Online).unwrap();
        let run_h = db.start_scan_run("ssd_hot", "full").unwrap();
        let run_n = db.start_scan_run("nas_bak", "full").unwrap();

        let mk = |sid: &str, rel: &str, hash: &str, role: FileRole| UpsertFileInput {
            storage_id: sid.into(),
            rel_path: rel.into(),
            file_name: rel.rsplit('/').next().unwrap().into(),
            file_stem: "IMG_1".into(),
            ext: ".jpg".into(),
            byte_size: 1024,
            mtime_ns: 100,
            ctime_ns: None,
            media_kind: MediaKind::Image,
            format: "jpeg".into(),
            role,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: None,
        };
        db.upsert_scanned_batch(
            &[
                mk("ssd_hot", "2026/IMG_1.JPG", "hash_ok", FileRole::Original),
                mk("ssd_hot", "2026/IMG_2.JPG", "hash_rot", FileRole::Original),
            ],
            run_h,
        )
        .unwrap();
        db.upsert_scanned_batch(
            &[mk("nas_bak", "2026/IMG_2.JPG", "hash_rot", FileRole::Backup)],
            run_n,
        )
        .unwrap();

        // Candidates return both files on ssd_hot
        let cands = db.select_verify_candidates("ssd_hot", None, None).unwrap();
        assert_eq!(cands.len(), 2);

        // Mark IMG_1 verified OK -> older_than future cutoff excludes it, keeping IMG_2 if unverified
        db.record_verify_ok_batch(&[cands[0].file_id]).unwrap();
        let remaining = db
            .select_verify_candidates("ssd_hot", Some("2000-01-01T00:00:00Z"), None)
            .unwrap();
        assert_eq!(remaining.len(), 0); // both have last_verified_at set on scan or verify

        // Mark IMG_2 corrupted & check healthy backup copy on nas_bak
        let rot = cands.iter().find(|c| c.rel_path == "2026/IMG_2.JPG").unwrap();
        db.mark_file_presence(rot.file_id, Presence::Corrupted)
            .unwrap();
        let copies = db
            .find_healthy_copies_elsewhere(rot.content_id, rot.file_id)
            .unwrap();
        assert_eq!(copies, vec!["nas_bak:2026/IMG_2.JPG".to_string()]);

        // Journal lifecycle: insert planned -> transition to committed; insert incomplete & failed
        let j1 = db
            .insert_journal_entry(&JournalEntryInput {
                op_group_id: "grp-1".into(),
                op_type: "copy".into(),
                state: "planned".into(),
                host_id: Some("h1".into()),
                asset_id: rot.asset_id,
                file_id: Some(rot.file_id),
                src_storage_id: Some("ssd_hot".into()),
                src_rel_path: Some("2026/IMG_2.JPG".into()),
                dst_storage_id: None,
                dst_rel_path: Some("out/IMG_2.JPG".into()),
                expected_algo: Some("blake3".into()),
                expected_hash: Some("hash_rot".into()),
                actual_hash: None,
                byte_size: Some(1024),
                error_message: None,
            })
            .unwrap();
        db.update_journal_state(j1, "committed", Some("hash_rot"), None)
            .unwrap();

        let _j2 = db
            .insert_journal_entry(&JournalEntryInput {
                op_group_id: "grp-2".into(),
                op_type: "verify".into(),
                state: "failed".into(),
                host_id: Some("h1".into()),
                asset_id: rot.asset_id,
                file_id: Some(rot.file_id),
                src_storage_id: Some("ssd_hot".into()),
                src_rel_path: Some("2026/IMG_2.JPG".into()),
                dst_storage_id: None,
                dst_rel_path: None,
                expected_algo: Some("blake3".into()),
                expected_hash: Some("hash_rot".into()),
                actual_hash: Some("hash_corrupted".into()),
                byte_size: Some(1024),
                error_message: Some("silent bit-rot detected".into()),
            })
            .unwrap();

        let _j3 = db
            .insert_journal_entry(&JournalEntryInput {
                op_group_id: "grp-3".into(),
                op_type: "quarantine".into(),
                state: "copied".into(),
                host_id: Some("h1".into()),
                asset_id: None,
                file_id: None,
                src_storage_id: Some("ssd_hot".into()),
                src_rel_path: Some("2026/IMG_1.JPG".into()),
                dst_storage_id: None,
                dst_rel_path: Some("quarantine/IMG_1.JPG".into()),
                expected_algo: Some("blake3".into()),
                expected_hash: Some("hash_ok".into()),
                actual_hash: None,
                byte_size: Some(1024),
                error_message: None,
            })
            .unwrap();

        let all = db.list_journal_entries(&JournalFilter::default()).unwrap();
        assert_eq!(all.len(), 3);
        let inc = db
            .list_journal_entries(&JournalFilter {
                incomplete_only: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(inc.len(), 1);
        assert_eq!(inc[0].op_type, "quarantine");
        assert_eq!(inc[0].state, "copied");

        // Quarantine & restore DB lifecycle preserves Asset ID
        let orig_aid = cands[0].asset_id;
        let qid = db
            .commit_quarantine_record(&QuarantineRecordInput {
                file_id: cands[0].file_id,
                asset_id: orig_aid,
                content_id: cands[0].content_id,
                orig_storage_id: "ssd_hot".into(),
                orig_rel_path: cands[0].rel_path.clone(),
                orig_role: "original".into(),
                quarantine_path: r"Q:\ssd_hot\2026\IMG_1.JPG".into(),
                hash_algo: "blake3".into(),
                hash_hex: "hash_ok".into(),
                byte_size: 1024,
                reason: "duplicate".into(),
            })
            .unwrap();
        assert_eq!(db.list_quarantine_records(true, None).unwrap().len(), 1);
        // File is no longer present while quarantined
        assert!(!db
            .find(&FindFilter::default())
            .unwrap()
            .iter()
            .any(|f| f.file_id == cands[0].file_id));

        // Restore brings file back as present with identical Asset ID
        db.commit_quarantine_restore(qid).unwrap();
        assert_eq!(db.list_quarantine_records(true, None).unwrap().len(), 0);
        let restored = db
            .find(&FindFilter::default())
            .unwrap()
            .into_iter()
            .find(|f| f.file_id == cands[0].file_id)
            .unwrap();
        assert_eq!(restored.asset_id, orig_aid);
        assert_eq!(restored.role, "original");
    }

    #[test]
    fn multi_domain_backup_stats_and_sync_candidates_work() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("pc", "Main PC", "windows").unwrap();
        let hot = StorageConfig {
            id: "ssd_hot".into(),
            root: PathBuf::from(r"G:\Photos"),
            media: MediaType::Nvme,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("pc-nvme".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        let eagle = StorageConfig {
            id: "nas_backup_eagle".into(),
            root: PathBuf::from(r"\\eagle\photos"),
            media: MediaType::Nas,
            tier: StorageTier::Backup,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::Managed,
            failure_domain: Some("nas-eagle".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        let saturn = StorageConfig {
            id: "nas_backup_saturn".into(),
            root: PathBuf::from(r"\\saturn\Photo"),
            media: MediaType::Nas,
            tier: StorageTier::Backup,
            access_mode: AccessMode::ReadOnly,
            backup_mode: BackupMode::External,
            failure_domain: Some("nas-saturn".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&hot, "pc", StorageStatus::Online).unwrap();
        db.upsert_storage(&eagle, "pc", StorageStatus::Online).unwrap();
        db.upsert_storage(&saturn, "pc", StorageStatus::Online).unwrap();
        let r_h = db.start_scan_run("ssd_hot", "full").unwrap();
        let r_e = db.start_scan_run("nas_backup_eagle", "full").unwrap();
        let r_s = db.start_scan_run("nas_backup_saturn", "full").unwrap();

        let mk = |sid: &str, rel: &str, hash: &str, role: FileRole| UpsertFileInput {
            storage_id: sid.into(),
            rel_path: rel.into(),
            file_name: rel.rsplit('/').next().unwrap().into(),
            file_stem: "IMG".into(),
            ext: ".jpg".into(),
            byte_size: 500,
            mtime_ns: 1,
            ctime_ns: None,
            media_kind: MediaKind::Image,
            format: "jpeg".into(),
            role,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: None,
        };

        // c1: hot + eagle + saturn (2 backup domains!)
        // c2: hot + eagle (1 backup domain)
        // c3: hot only (0 backup domains -> sync candidate for eagle!)
        db.upsert_scanned_batch(
            &[
                mk("ssd_hot", "2026/A.JPG", "h1", FileRole::Original),
                mk("ssd_hot", "2026/B.JPG", "h2", FileRole::Original),
                mk("ssd_hot", "2026/C.JPG", "h3", FileRole::Original),
            ],
            r_h,
        )
        .unwrap();
        db.upsert_scanned_batch(
            &[
                mk("nas_backup_eagle", "2026/A.JPG", "h1", FileRole::Backup),
                mk("nas_backup_eagle", "2026/B.JPG", "h2", FileRole::Backup),
            ],
            r_e,
        )
        .unwrap();
        db.upsert_scanned_batch(
            &[mk("nas_backup_saturn", "2026/A.JPG", "h1", FileRole::Backup)],
            r_s,
        )
        .unwrap();

        let st = db.stats().unwrap();
        assert_eq!(st.total_contents, 3);
        assert_eq!(st.backed_up_contents, 2);
        assert_eq!(st.backed_up_2plus_domains, 1);
        assert_eq!(st.by_backup_domain.len(), 2);
        assert!(st.by_backup_domain.iter().any(|b| b.label == "nas-eagle" && b.count == 2));
        assert!(st.by_backup_domain.iter().any(|b| b.label == "nas-saturn" && b.count == 1));

        // Sync candidates for eagle: only C.JPG!
        let cands = db
            .select_sync_backup_candidates(
                "nas_backup_eagle",
                "nas-eagle",
                None,
                None,
                false,
                false,
                None,
            )
            .unwrap();
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].rel_path, "2026/C.JPG");
    }

    #[test]
    fn warm_tier_and_storage_priority_ordering_works() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Database::open(&dir.path().join("warm_prio.db")).unwrap();
        db.upsert_host("pc", "PC", "windows").unwrap();

        let mk_storage = |id: &str, media: MediaType, tier: StorageTier, priority: Option<i32>| StorageConfig {
            id: id.into(),
            root: dir.path().join(id),
            media,
            tier,
            access_mode: AccessMode::Managed,
            backup_mode: if tier == StorageTier::Backup {
                BackupMode::Managed
            } else {
                BackupMode::None
            },
            failure_domain: Some(id.into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority,
            io_workers: None,
            exclude_paths: vec![],
        };

        let nvme_main = mk_storage("nvme_main", MediaType::Nvme, StorageTier::Hot, Some(110));
        let nvme_sub = mk_storage("nvme_sub", MediaType::Nvme, StorageTier::Hot, None); // default 100
        let sata_warm = mk_storage("sata_warm", MediaType::Ssd, StorageTier::Warm, None); // default 65
        let hdd_arch = mk_storage("hdd_arch", MediaType::Hdd, StorageTier::Archive, None); // default 30
        let nas_bak = mk_storage("nas_bak", MediaType::Nas, StorageTier::Backup, None); // default 10

        assert_eq!(nvme_main.effective_priority(), 110);
        assert_eq!(nvme_sub.effective_priority(), 100);
        assert_eq!(sata_warm.effective_priority(), 65);
        assert_eq!(hdd_arch.effective_priority(), 30);
        assert_eq!(nas_bak.effective_priority(), 10);

        for s in [&nvme_main, &nvme_sub, &sata_warm, &hdd_arch, &nas_bak] {
            db.upsert_storage(s, "pc", StorageStatus::Online).unwrap();
        }

        let mk_file = |sid: &str, path: &str, hash: &str| UpsertFileInput {
            storage_id: sid.into(),
            rel_path: path.into(),
            file_name: path.rsplit('/').next().unwrap().into(),
            file_stem: "IMG".into(),
            ext: ".jpg".into(),
            byte_size: 4096,
            mtime_ns: 1000,
            ctime_ns: None,
            media_kind: MediaKind::Image,
            format: "jpeg".into(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: None,
        };

        // Photo 1 exists on HDD Archive (shorter path), SATA Warm, NVMe Sub, and NVMe Main (longer path).
        // Priority must win over path length: nvme_main (110) must be kept & chosen as backup read source!
        let r_hdd = db.start_scan_run("hdd_arch", "full").unwrap();
        let r_warm = db.start_scan_run("sata_warm", "full").unwrap();
        let r_sub = db.start_scan_run("nvme_sub", "full").unwrap();
        let r_main = db.start_scan_run("nvme_main", "full").unwrap();

        db.upsert_scanned_batch(
            &[
                mk_file("hdd_arch", "a.jpg", "hash_photo1"),
                mk_file("hdd_arch", "b.jpg", "hash_photo2"),
            ],
            r_hdd,
        )
        .unwrap();
        db.upsert_scanned_batch(
            &[
                mk_file("sata_warm", "2026/a.jpg", "hash_photo1"),
                mk_file("sata_warm", "2026/2026_05/b.jpg", "hash_photo2"),
            ],
            r_warm,
        )
        .unwrap();
        db.upsert_scanned_batch(
            &[mk_file("nvme_sub", "2026/2026_05/sub/a.jpg", "hash_photo1")],
            r_sub,
        )
        .unwrap();
        db.upsert_scanned_batch(
            &[mk_file("nvme_main", "2026/2026_05/main/deep/a.jpg", "hash_photo1")],
            r_main,
        )
        .unwrap();

        // Duplicate keep selection:
        // - hash_photo1: nvme_main (110) wins over nvme_sub (100), sata_warm (65), hdd_arch (30)
        // - hash_photo2: sata_warm (65) wins over hdd_arch (30)
        let dups = db.find_duplicates(&DuplicateFilter::default()).unwrap();
        assert_eq!(dups.groups.len(), 2);
        let g1 = dups.groups.iter().find(|g| g.hash_hex == "hash_photo1").unwrap();
        assert_eq!(g1.files[0].storage_id, "nvme_main");
        assert_eq!(g1.files[0].recommendation, "keep");
        let g2 = dups.groups.iter().find(|g| g.hash_hex == "hash_photo2").unwrap();
        assert_eq!(g2.files[0].storage_id, "sata_warm");
        assert_eq!(g2.files[0].recommendation, "keep");

        // Sync-backup source selection prefers highest priority online copy!
        let cands = db
            .select_sync_backup_candidates("nas_bak", "nas_bak", None, None, false, false, None)
            .unwrap();
        assert_eq!(cands.len(), 2);
        let c1 = cands.iter().find(|c| c.hash_hex == "hash_photo1").unwrap();
        assert_eq!(c1.src_storage_id, "nvme_main");
        let c2 = cands.iter().find(|c| c.hash_hex == "hash_photo2").unwrap();
        assert_eq!(c2.src_storage_id, "sata_warm");
    }

    #[test]
    fn find_presence_filter_and_prune_missing_clean_orphans() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("prune_test.db");
        let mut db = Database::open(&db_path).unwrap();
        db.upsert_host("nas", "NAS", "freebsd").unwrap();
        let nas_bak = StorageConfig {
            id: "nas_bak".into(),
            root: dir.path().join("nas_bak"),
            media: MediaType::Hdd,
            tier: StorageTier::Backup,
            access_mode: AccessMode::ReadOnly,
            backup_mode: BackupMode::External,
            failure_domain: Some("nas".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: Some(0),
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&nas_bak, "nas", StorageStatus::Online)
            .unwrap();

        let mk_file = |rel: &str, hash: &str| UpsertFileInput {
            storage_id: "nas_bak".into(),
            rel_path: rel.into(),
            file_name: rel.rsplit('/').next().unwrap_or(rel).into(),
            file_stem: "stem".into(),
            ext: ".jpg".into(),
            byte_size: 4096,
            mtime_ns: 1,
            ctime_ns: None,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            media_kind: MediaKind::Image,
            format: "jpeg".into(),
            role: FileRole::Original,
            metadata: None,
        };

        let r1 = db.start_scan_run("nas_bak", "full").unwrap();
        db.upsert_scanned_batch(
            &[
                mk_file("2026/IMG_0001.JPG", "h_keep"),
                mk_file("2026/._IMG_0001.JPG", "h_dot_apple"),
                mk_file("2026/IMG_GONE.JPG", "h_other_missing"),
            ],
            r1,
        )
        .unwrap();

        // Mark ._IMG_0001.JPG and IMG_GONE.JPG as missing (simulate scan_run r2 only seeing IMG_0001.JPG)
        let r2 = db.start_scan_run("nas_bak", "incremental").unwrap();
        let keep_id = db
            .find(&FindFilter::default())
            .unwrap()
            .into_iter()
            .find(|r| r.rel_path == "2026/IMG_0001.JPG")
            .unwrap()
            .file_id;
        db.touch_unchanged_files(&[keep_id], r2).unwrap();
        let missing = db.mark_unseen_as_missing("nas_bak", r2).unwrap();
        assert_eq!(missing, 2);

        // Default find returns only present
        let present = db.find(&FindFilter::default()).unwrap();
        assert_eq!(present.len(), 1);
        assert_eq!(present[0].rel_path, "2026/IMG_0001.JPG");
        assert_eq!(present[0].presence, "present");

        // find --presence missing returns the 2 missing files
        let missing_rows = db
            .find(&FindFilter {
                presence: Some("missing".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(missing_rows.len(), 2);
        assert!(missing_rows.iter().all(|r| r.presence == "missing"));

        // find --presence all returns all 3
        let all_rows = db
            .find(&FindFilter {
                presence: Some("all".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(all_rows.len(), 3);

        // Invalid presence filter fails closed
        let err = db.find(&FindFilter {
            presence: Some("bogus".into()),
            ..Default::default()
        });
        assert!(err.is_err());

        // Dry-run prune on "._" via read-only handle mutates nothing
        let mut ro_db = Database::open_read_only(&db_path).unwrap();
        let dry_report = ro_db
            .prune_missing(
                &PruneMissingFilter {
                    storage_id: Some("nas_bak".into()),
                    path_contains: Some("._".into()),
                    sample_limit: Some(10),
                    ..Default::default()
                },
                true,
            )
            .unwrap();
        assert!(dry_report.dry_run);
        assert_eq!(dry_report.matched_files, 1);
        assert_eq!(dry_report.deleted_files, 0);
        assert_eq!(dry_report.sample_paths, vec!["nas_bak:/2026/._IMG_0001.JPG"]);

        // Unlimited sample_limit (None) returns all matching missing paths
        let all_dry = ro_db
            .prune_missing(
                &PruneMissingFilter {
                    storage_id: Some("nas_bak".into()),
                    path_contains: None,
                    sample_limit: None,
                    ..Default::default()
                },
                true,
            )
            .unwrap();
        assert_eq!(all_dry.matched_files, 2);
        assert_eq!(all_dry.sample_paths.len(), 2);
        drop(ro_db);

        // Apply prune only to "._" missing files; IMG_0001.JPG (present) and IMG_GONE.JPG (other missing) stay intact
        let report = db
            .prune_missing(
                &PruneMissingFilter {
                    storage_id: Some("nas_bak".into()),
                    path_contains: Some("._".into()),
                    sample_limit: Some(10),
                    ..Default::default()
                },
                false,
            )
            .unwrap();
        assert!(!report.dry_run);
        assert_eq!(report.matched_files, 1);
        assert_eq!(report.deleted_files, 1);
        assert_eq!(report.deleted_orphan_assets, 1);
        assert_eq!(report.deleted_orphan_contents, 1);

        let st = db.status().unwrap();
        assert_eq!(st.total_present_files, 1);
        assert_eq!(st.total_missing_files, 1);
        assert_eq!(st.total_assets, 2);
        assert_eq!(st.total_contents, 2);
    }

    #[test]
    fn storage_coverage_matrix_detects_overlaps_and_unbacked() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Database::open(&dir.path().join("coverage.db")).unwrap();
        db.upsert_host("pc", "PC", "windows").unwrap();

        let mk_st = |id: &str, media: MediaType, tier: StorageTier, domain: &str| StorageConfig {
            id: id.into(),
            root: dir.path().join(id),
            media,
            tier,
            access_mode: AccessMode::Managed,
            backup_mode: if tier == StorageTier::Backup {
                BackupMode::Managed
            } else {
                BackupMode::None
            },
            failure_domain: Some(domain.into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };

        let eagle = mk_st("nas_backup_eagle", MediaType::Hdd, StorageTier::Backup, "nas-eagle");
        let hot_g = mk_st("ssd_hot_g", MediaType::Nvme, StorageTier::Hot, "pc-g");
        let warm_i = mk_st("ssd_warm_i", MediaType::Ssd, StorageTier::Warm, "pc-i");
        let arch_f = mk_st("hdd_archive_f", MediaType::Hdd, StorageTier::Archive, "pc-f");
        for s in [&eagle, &hot_g, &warm_i, &arch_f] {
            db.upsert_storage(s, "pc", StorageStatus::Online).unwrap();
        }

        let mk_f = |sid: &str, name: &str, hash: &str, role: FileRole| UpsertFileInput {
            storage_id: sid.into(),
            rel_path: format!("2026/{name}"),
            file_name: name.into(),
            file_stem: name.into(),
            ext: ".jpg".into(),
            byte_size: 1000,
            mtime_ns: 1000,
            ctime_ns: None,
            media_kind: MediaKind::Image,
            format: "jpeg".into(),
            role,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: None,
        };

        let r_e = db.start_scan_run("nas_backup_eagle", "full").unwrap();
        let r_g = db.start_scan_run("ssd_hot_g", "full").unwrap();
        let r_i = db.start_scan_run("ssd_warm_i", "full").unwrap();
        let r_f = db.start_scan_run("hdd_archive_f", "full").unwrap();

        // h1: eagle + hot_g (backed up, no local overlap)
        // h2: eagle + warm_i + arch_f (backed up, local overlap!)
        // h3: eagle only (backup only)
        // h4: hot_g only (UNBACKED!)
        db.upsert_scanned_batch(
            &[
                mk_f("nas_backup_eagle", "1.jpg", "h1", FileRole::Backup),
                mk_f("nas_backup_eagle", "2.jpg", "h2", FileRole::Backup),
                mk_f("nas_backup_eagle", "3.jpg", "h3", FileRole::Backup),
            ],
            r_e,
        )
        .unwrap();
        db.upsert_scanned_batch(
            &[
                mk_f("ssd_hot_g", "1.jpg", "h1", FileRole::Original),
                mk_f("ssd_hot_g", "4.jpg", "h4", FileRole::Original),
            ],
            r_g,
        )
        .unwrap();
        db.upsert_scanned_batch(
            &[mk_f("ssd_warm_i", "2.jpg", "h2", FileRole::Original)],
            r_i,
        )
        .unwrap();
        db.upsert_scanned_batch(
            &[mk_f("hdd_archive_f", "2.jpg", "h2", FileRole::Original)],
            r_f,
        )
        .unwrap();

        let cov = db.storage_coverage_matrix().unwrap();
        assert_eq!(cov.total_contents, 4);
        assert_eq!(cov.backed_up_contents, 3);
        assert_eq!(cov.unbacked_contents, 1);
        assert_eq!(cov.local_overlap_contents, 1);
        assert_eq!(cov.storages[0].storage_id, "nas_backup_eagle"); // backup on top
        assert_eq!(cov.storages[1].storage_id, "ssd_hot_g"); // hot next
        assert_eq!(cov.storages[2].storage_id, "ssd_warm_i"); // warm next
        assert_eq!(cov.storages[3].storage_id, "hdd_archive_f"); // archive last
        // Unbacked segment is placed last (rightmost)
        assert!(!cov.segments.last().unwrap().has_backup);
        assert_eq!(cov.segments.last().unwrap().storage_ids, vec!["ssd_hot_g"]);
    }

    #[test]
    fn date_and_format_probe_starts_at_the_requested_ceiling() {
        let mut db = Database::open_in_memory().unwrap();
        db.seed_synthetic_benchmark(120).unwrap();
        db.conn.execute_batch(
            "UPDATE assets SET captured_at = '2020-01-01';
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<2100)
             INSERT INTO assets(public_id, captured_at, created_at, updated_at)
             SELECT 'newer-' || i, '2026-01-01', '2026-01-01', '2026-01-01' FROM n;"
        ).unwrap();
        let mut filter = FindFilter {
            from_date: Some("2020-01-01".into()),
            to_date: Some("2020-01-01".into()),
            format: Some("JpEg".into()),
            limit: Some(5),
            ..Default::default()
        };
        let first = db.query_find_page(&filter, FindPlan::DatedPrefix).unwrap();
        assert!(first.has_more);
        filter.cursor = Some(FindCursor::decode(first.next_cursor.as_deref().unwrap()).unwrap());
        let next = db.find_page(&filter).unwrap();
        assert!(next.has_more);
        assert!(next.items[0].file_id > first.items.last().unwrap().file_id);
        assert_eq!(
            serde_json::to_value(next).unwrap(),
            serde_json::to_value(db.query_find_page(&filter, FindPlan::General).unwrap()).unwrap()
        );
    }

    #[test]
    fn gear_find_pages_match_full_search_across_date_cutoff() {
        let mut db = Database::open_in_memory().unwrap();
        db.seed_synthetic_benchmark(120).unwrap();
        db.conn.execute_batch(
            "UPDATE assets SET
                camera_model = CASE WHEN id % 2 = 0 THEN 'Demo Camera' END,
                lens_model = CASE WHEN id % 3 = 0 THEN 'Zoom 100' END,
                captured_at = CASE WHEN id % 5 <> 0 THEN '2025-01-01' END;"
        ).unwrap();
        for (camera, lens) in [
            (Some("cAm"), None),
            (None, Some("OOM")),
            (Some("cAm"), Some("OOM")),
        ] {
            let mut filter = FindFilter {
                camera: camera.map(String::from),
                lens: lens.map(String::from),
                storage_id: Some("nas_backup_bench".into()),
                ..Default::default()
            };
            let expected = db.find(&filter).unwrap();
            assert!(expected.len() > 6);
            assert!(expected.last().unwrap().captured_at.is_none());
            filter.limit = Some(3);
            assert!(db.query_find_page(&filter, FindPlan::DatedPrefix).unwrap().has_more);
            for chunk in expected.chunks(3) {
                let page = db.find_page(&filter).unwrap();
                assert_eq!(
                    serde_json::to_value(&page.items).unwrap(),
                    serde_json::to_value(chunk).unwrap()
                );
                filter.cursor = page.next_cursor.as_deref().map(|s| FindCursor::decode(s).unwrap());
            }
            assert!(filter.cursor.is_none());
        }
    }

    #[test]
    fn date_tail_preserves_cursor_order_across_unlinked_null_and_empty_dates() {
        let mut db = Database::open_in_memory().unwrap();
        db.seed_synthetic_benchmark(60).unwrap();
        db.conn.execute_batch(
            "UPDATE assets SET captured_at = CASE id % 3
                WHEN 0 THEN NULL WHEN 1 THEN '' ELSE '2025-01-01' END;
             UPDATE files SET asset_id = NULL WHERE id % 7 = 0;
             UPDATE files SET presence = 'missing' WHERE id % 11 = 0;"
        ).unwrap();
        for format in [None, Some("jpeg".to_owned())] {
            let mut filter = FindFilter { format, ..Default::default() };
            let rows = db.find(&filter).unwrap();
            let dated = rows.iter().take_while(|r| {
                r.captured_at.as_deref().is_some_and(|s| !s.is_empty())
            }).count();
            assert!(dated > 1 && rows.len() > dated + 5);
            filter.limit = Some(5);
            filter.cursor = Some(FindCursor {
                captured_at: "2025-01-01".into(),
                file_id: rows[dated - 2].file_id,
            });
            for chunk in rows[dated - 1..].chunks(5) {
                let page = db.find_page(&filter).unwrap();
                let reference = db.query_find_page(&filter, FindPlan::General).unwrap();
                assert_eq!(serde_json::to_value(&page).unwrap(), serde_json::to_value(reference).unwrap());
                assert_eq!(serde_json::to_value(&page.items).unwrap(), serde_json::to_value(chunk).unwrap());
                filter.cursor = page.next_cursor.as_deref().map(|s| FindCursor::decode(s).unwrap());
            }
            assert!(filter.cursor.is_none());
        }
    }

    #[test]
    fn find_probe_handles_cutoff_ties_and_sparse_matches() {
        let mut db = Database::open_in_memory().unwrap();
        db.seed_synthetic_benchmark(120).unwrap();
        db.conn.execute_batch(
            "UPDATE assets SET captured_at = '2025-01-01';
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<2100)
             INSERT INTO assets(public_id, captured_at, created_at, updated_at)
             SELECT 'unused-' || i, '2025-01-01', '2025-01-01', '2025-01-01' FROM n;"
        ).unwrap();
        for date in ["2025-01-01", "2026-01-01"] {
            db.conn.execute(
                "UPDATE assets SET captured_at=? WHERE public_id LIKE 'unused-%'", [date],
            ).unwrap();
            let filter = FindFilter {
                storage_id: Some("ssd_hot_bench".into()),
                presence: Some("PRESENT".into()),
                ..Default::default()
            };
            let expected = db.find(&filter).unwrap();
            assert!(expected.len() > 10);
            let mut paged = FindFilter { limit: Some(5), ..filter };
            for chunk in expected.chunks(5) {
                let page = db.find_page(&paged).unwrap();
                assert_eq!(
                    serde_json::to_value(&page.items).unwrap(),
                    serde_json::to_value(chunk).unwrap()
                );
                paged.cursor = page.next_cursor.as_deref().map(|s| FindCursor::decode(s).unwrap());
            }
            assert!(paged.cursor.is_none());
        }
    }

    #[test]
    fn sparse_exposure_matches_include_undated_assets_for_common_formats() {
        let mut db = Database::open_in_memory().unwrap();
        db.seed_synthetic_benchmark(2 * (FIND_PROBE_ASSETS as usize + 2)).unwrap();
        db.conn.execute_batch(
            "UPDATE assets SET iso = CASE WHEN id <= 3 THEN 65535 ELSE NULL END,
                captured_at = CASE WHEN id <> 1 THEN '2025-01-01' END;"
        ).unwrap();
        let filter = FindFilter {
            min_iso: Some(65535),
            max_iso: Some(65535),
            format: Some("JpEg".into()),
            limit: Some(3),
            ..Default::default()
        };
        let page = db.find_page(&filter).unwrap();
        assert_eq!(page.items.len(), 3);
        assert!(page.items[2].captured_at.is_none());
        assert!(!page.has_more);
        let reference = db.query_find_page(&filter, FindPlan::General).unwrap();
        assert_eq!(serde_json::to_value(page).unwrap(), serde_json::to_value(reference).unwrap());
    }

    #[test]
    fn bounded_find_matches_unbounded_results_across_filters_and_sort_modes() {
        let mut db = Database::open_in_memory().unwrap();
        db.seed_synthetic_benchmark(120).unwrap();
        // Exercise ties, NULL/empty dates, missing rows and files without Asset/Content joins.
        db.conn.execute_batch(
            "UPDATE assets SET captured_at = CASE id % 4
                WHEN 0 THEN NULL WHEN 1 THEN '' WHEN 2 THEN '2025-01-01T12:00:00'
                ELSE '2024-01-01T12:00:00' END;
             UPDATE files SET presence = 'missing' WHERE id % 7 = 0;
             UPDATE files SET asset_id = NULL, content_id = NULL WHERE id % 13 = 0;
             UPDATE files SET asset_id = NULL WHERE id % 17 = 0;",
        ).unwrap();
        let filters = vec![
            FindFilter::default(),
            FindFilter { presence: Some("all".into()), ..Default::default() },
            FindFilter { presence: Some("missing".into()), ..Default::default() },
            FindFilter { presence: Some("corrupted".into()), ..Default::default() },
            FindFilter { storage_id: Some("ssd_hot_bench".into()), ..Default::default() },
            FindFilter { camera: Some("Canon".into()), lens: Some("100".into()), ..Default::default() },
            FindFilter { camera: Some("%".into()), ..Default::default() },
            FindFilter { lens: Some("missing-model".into()), ..Default::default() },
            FindFilter { format: Some("jpeg".into()), ..Default::default() },
            FindFilter { format: Some(String::new()), ..Default::default() },
            FindFilter { format: Some("unknown-format".into()), ..Default::default() },
            FindFilter {
                format: Some("JPEG".into()),
                from_date: Some("2024-01-01T12:00:00".into()),
                to_date: Some("2025-01-01T12:00:00".into()),
                storage_id: Some("ssd_hot_bench".into()),
                ..Default::default()
            },
            FindFilter { from_date: Some("2025-01-01".into()), ..Default::default() },
            FindFilter { to_date: Some("2024-12-31".into()), ..Default::default() },
            FindFilter { path_prefix: Some("no_match".into()), ..Default::default() },
            FindFilter { path_contains: Some("IMG".into()), path_regex: Some("(?i)img".into()), ..Default::default() },
            FindFilter { asset_id: Some(1), ..Default::default() },
            FindFilter { file_id: Some(13), ..Default::default() },
            FindFilter { role: Some("original".into()), ..Default::default() },
            FindFilter { role: Some("unknown".into()), ..Default::default() },
            FindFilter { min_iso: Some(100), max_iso: Some(800), ..Default::default() },
            FindFilter { min_iso: Some(65536), ..Default::default() },
            FindFilter { min_focal_mm: Some(10.0), max_focal_mm: Some(800.0), ..Default::default() },
            FindFilter { min_f_number: Some(5.6), max_f_number: Some(5.6), ..Default::default() },
            FindFilter { min_iso: Some(100), format: Some("JPEG".into()), ..Default::default() },
            FindFilter {
                role: Some("OrIgInAl".into()),
                on_storages: vec!["ssd_hot_bench".into(), "absent".into()],
                ..Default::default()
            },
            FindFilter { unbacked_only: true, ..Default::default() },
            FindFilter { on_storages: vec!["nas_backup_bench".into()], ..Default::default() },
            FindFilter { not_on_storages: vec!["nas_backup_bench".into()], ..Default::default() },
            FindFilter { added_since: Some("2000-01-01".into()), ..Default::default() },
            FindFilter { updated_since: Some("2000-01-01".into()), ..Default::default() },
        ];
        for filter in filters {
            // Unlimited queries retain the original full-row query path as the reference.
            let expected = db.find_page(&filter).unwrap().items;
            for limit in [1, 3, 100] {
                let page = db.find_page(&FindFilter { limit: Some(limit), ..filter.clone() }).unwrap();
                let n = expected.len().min(limit as usize);
                assert_eq!(serde_json::to_value(&page.items).unwrap(),
                    serde_json::to_value(&expected[..n]).unwrap(), "filter={filter:?}");
                assert_eq!(page.has_more, expected.len() > n);
                assert_eq!(page.next_cursor.is_some(), page.has_more);
            }
            if filter.added_since.is_some() || filter.updated_since.is_some() { continue; }
            let mut all = Vec::new();
            let mut cursor = None;
            loop {
                let page = db.find_page(&FindFilter { limit: Some(3), cursor, ..filter.clone() }).unwrap();
                all.extend(page.items);
                if !page.has_more { break; }
                cursor = Some(FindCursor::decode(page.next_cursor.as_deref().unwrap()).unwrap());
            }
            assert_eq!(serde_json::to_value(all).unwrap(), serde_json::to_value(expected).unwrap(),
                "paged filter={filter:?}");
        }
    }

    #[test]
    fn storage_heartbeat_preserves_summaries_and_reports_current_observation() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_host("pc", "test", "windows").unwrap();
        let mut st = StorageConfig {
            id: "hot".into(), root: "/hot".into(),
            media: wing_photovault_core::model::MediaType::Nvme,
            tier: wing_photovault_core::model::StorageTier::Hot,
            access_mode: wing_photovault_core::model::AccessMode::Managed,
            backup_mode: wing_photovault_core::model::BackupMode::None,
            volume_id: Some("known".into()), failure_domain: None, backup_domain: None,
            priority: None, io_workers: None, sealed: false, min_free_gb: None, exclude_paths: vec![],
        };
        db.upsert_storage(&st, "pc", StorageStatus::Online).unwrap();
        db.conn.execute("UPDATE storages SET last_seen_at = 'old'", []).unwrap();
        db.refresh_standard_summaries().unwrap();
        let gen = db.catalog_generation().unwrap();
        st.volume_id = None;
        db.upsert_storage(&st, "pc", StorageStatus::Online).unwrap();
        assert_eq!(db.catalog_generation().unwrap(), gen);
        let seen = db.status_uncached().unwrap().storages.remove(0).last_seen_at;
        assert_ne!(seen.as_deref(), Some("old"));
        assert_eq!(db.status().unwrap().storages[0].last_seen_at, seen);
        assert_eq!(db.stats().unwrap().by_storage[0].last_seen_at, seen);
        assert!(db.read_summary_cache::<StorageCoverageReport>("coverage").unwrap().is_some());
        db.upsert_storage(&st, "pc", StorageStatus::Offline).unwrap();
        assert_eq!(db.catalog_generation().unwrap(), gen + 1);
        assert!(db.read_summary_cache::<StorageCoverageReport>("coverage").unwrap().is_some());
        assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_none());
        assert_eq!(db.status().unwrap().storages[0].last_seen_at, seen);
        assert_eq!(db.status().unwrap().storages[0].status, "offline");
        db.upsert_storage(&st, "pc", StorageStatus::Offline).unwrap();
        assert_eq!(db.catalog_generation().unwrap(), gen + 1);
        st.backup_domain = Some("new".into());
        db.upsert_storage(&st, "pc", StorageStatus::Offline).unwrap();
        assert_eq!(db.catalog_generation().unwrap(), gen + 2);
        assert!(db.read_summary_cache::<StorageCoverageReport>("coverage").unwrap().is_none());
    }

    #[test]
    fn partial_refresh_does_not_rewrite_hits_or_revive_stale_entries() {
        let mut db = Database::open_in_memory().unwrap();
        db.seed_synthetic_benchmark(8).unwrap();
        db.refresh_standard_summaries().unwrap();
        db.conn.execute_batch(
            "UPDATE summary_cache SET computed_at = 'original';
             UPDATE summary_cache SET payload_json = 'invalid' WHERE cache_key = 'stats:default';"
        ).unwrap();
        db.refresh_standard_summaries().unwrap();
        let untouched: i64 = db.conn.query_row(
            "SELECT COUNT(*) FROM summary_cache WHERE computed_at = 'original'", [], |r| r.get(0),
        ).unwrap();
        assert_eq!(untouched, 2);
        assert!(db.read_summary_cache::<StatsReport>("stats:default").unwrap().is_some());

        for key in ["by_year:default", "gear_history:default", "focal_dist:default", "custom"] {
            db.write_summary_cache(key, &42).unwrap();
        }
        db.mark_file_presence(1, Presence::Missing).unwrap();
        for key in ["by_year:default", "gear_history:default", "focal_dist:default"] {
            assert_eq!(db.read_summary_cache::<i64>(key).unwrap(), Some(42));
        }
        assert_eq!(db.read_summary_cache::<i64>("custom").unwrap(), None);
        let tx = db.conn.transaction().unwrap();
        advance_summaries(&tx, SummaryChange::Metadata).unwrap();
        tx.commit().unwrap();
        for key in ["status", "coverage", "stats:default", "by_year:default"] {
            assert!(db.read_summary_cache::<serde_json::Value>(key).unwrap().is_none());
        }
    }

    #[test]
    fn presence_and_summary_invalidation_roll_back_together() {
        let mut db = Database::open_in_memory().unwrap();
        db.seed_synthetic_benchmark(2).unwrap();
        db.refresh_standard_summaries().unwrap();
        let gen = db.catalog_generation().unwrap();
        db.conn.execute_batch(
            "CREATE TEMP TRIGGER fail_generation BEFORE UPDATE ON catalog_meta
             BEGIN SELECT RAISE(ABORT, 'fail generation'); END;"
        ).unwrap();
        assert!(db.mark_file_presence(1, Presence::Missing).is_err());
        assert!(db.mark_unseen_as_missing("ssd_hot_bench", -1).is_err());
        assert_eq!(db.catalog_generation().unwrap(), gen);
        assert_eq!(db.status_uncached().unwrap().total_present_files, 2);
        assert_eq!(db.status().unwrap().total_present_files, 2);
    }

    #[test]
    fn summary_cache_hits_and_invalidates_on_catalog_mutation() {
        use wing_photovault_core::model::{AccessMode, BackupMode, MediaType, StorageTier};

        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("h1", "host1", "windows").unwrap();
        let hot = StorageConfig {
            id: "ssd_hot".into(),
            root: PathBuf::from("/hot"),
            media: MediaType::Nvme,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("pc".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&hot, "h1", StorageStatus::Online).unwrap();
        let r1 = db.start_scan_run("ssd_hot", "full").unwrap();
        db.upsert_scanned_batch(
            &[UpsertFileInput {
                storage_id: "ssd_hot".into(),
                rel_path: "a.jpg".into(),
                file_name: "a.jpg".into(),
                file_stem: "a".into(),
                ext: "jpg".into(),
                byte_size: 1000,
                mtime_ns: 1,
                ctime_ns: None,
                media_kind: MediaKind::Image,
                format: "jpeg".into(),
                role: FileRole::Original,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: "h1".into(),
                partial_hash: None,
                metadata: None,
            }],
            r1,
        )
        .unwrap();

        let gen1 = db.catalog_generation().unwrap();
        assert!(gen1 >= 2);
        assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_none());

        // Pre-aggregate standard summaries -> cache must hit for status, coverage, stats:default
        db.refresh_standard_summaries().unwrap();
        let cached_status = db.read_summary_cache::<StatusReport>("status").unwrap().unwrap();
        let cached_stats = db.read_summary_cache::<StatsReport>("stats:default").unwrap().unwrap();
        assert_eq!(serde_json::to_value(cached_stats).unwrap(),
            serde_json::to_value(db.stats_filtered_uncached(&StatsFilter::default()).unwrap()).unwrap());
        db.publish_if_current(gen1 - 1, || panic!("stale results must be discarded")).unwrap();
        let failed = db.publish_if_current(gen1, || {
            db.write_summary_cache("partial", &123)?;
            Err(DbError::InvalidInput("simulate interrupted refresh".into()))
        });
        assert!(failed.is_err());
        assert_eq!(db.read_summary_cache::<i64>("partial").unwrap(), None);
        assert_eq!(cached_status.total_present_files, 1);
        assert!(db
            .read_summary_cache::<StorageCoverageReport>("coverage")
            .unwrap()
            .is_some());
        assert!(db
            .read_summary_cache::<StatsReport>("stats:default")
            .unwrap()
            .is_some());

        // Mutate catalog -> generation advances and old cache entries are ignored automatically
        db.upsert_scanned_batch(
            &[UpsertFileInput {
                storage_id: "ssd_hot".into(),
                rel_path: "b.jpg".into(),
                file_name: "b.jpg".into(),
                file_stem: "b".into(),
                ext: "jpg".into(),
                byte_size: 2000,
                mtime_ns: 2,
                ctime_ns: None,
                media_kind: MediaKind::Image,
                format: "jpeg".into(),
                role: FileRole::Original,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: "h2".into(),
                partial_hash: None,
                metadata: None,
            }],
            r1,
        )
        .unwrap();

        let gen2 = db.catalog_generation().unwrap();
        assert!(gen2 > gen1);
        assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_none());
        assert_eq!(db.status().unwrap().total_present_files, 2);
    }

    #[test]
    fn sync_backup_skip_exported_only_skips_when_parent_original_backed_up() {
        use wing_photovault_core::model::{AccessMode, BackupMode, MediaType, StorageTier};

        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("h1", "host1", "windows").unwrap();
        let hot = StorageConfig {
            id: "ssd_hot".into(),
            root: PathBuf::from("/hot"),
            media: MediaType::Nvme,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("pc".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: Some(100),
            io_workers: None,
            exclude_paths: vec![],
        };
        let bak = StorageConfig {
            id: "nas_bak".into(),
            root: PathBuf::from("/bak"),
            media: MediaType::Nas,
            tier: StorageTier::Backup,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::Managed,
            failure_domain: Some("nas".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: Some(20),
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&hot, "h1", StorageStatus::Online).unwrap();
        db.upsert_storage(&bak, "h1", StorageStatus::Online).unwrap();

        let r_hot = db.start_scan_run("ssd_hot", "full").unwrap();
        let r_bak = db.start_scan_run("nas_bak", "full").unwrap();

        // Asset 1: RAW backed up on nas_bak + retouched exported JPEG on ssd_hot
        // Asset 2: RAW NOT backed up yet + retouched exported JPEG on ssd_hot
        let mk_meta = |ts: &str| {
            Some(ExtractedMetadata {
                extractor: "native".into(),
                captured_at: Some(ts.into()),
                camera_model: Some("Canon EOS R5".into()),
                ..Default::default()
            })
        };
        db.upsert_scanned_batch(
            &[
                UpsertFileInput {
                    storage_id: "ssd_hot".into(),
                    rel_path: "2026/IMG_0001.CR3".into(),
                    file_name: "IMG_0001.CR3".into(),
                    file_stem: "IMG_0001".into(),
                    ext: "cr3".into(),
                    byte_size: 40_000_000,
                    mtime_ns: 1,
                    ctime_ns: None,
                    media_kind: MediaKind::Raw,
                    format: "cr3".into(),
                    role: FileRole::Original,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: "raw1".into(),
                    partial_hash: None,
                    metadata: mk_meta("2026-10-01T10:00:00"),
                },
                UpsertFileInput {
                    storage_id: "ssd_hot".into(),
                    rel_path: "2026/Export/IMG_0001.JPG".into(),
                    file_name: "IMG_0001.JPG".into(),
                    file_stem: "IMG_0001".into(),
                    ext: "jpg".into(),
                    byte_size: 3_000_000,
                    mtime_ns: 2,
                    ctime_ns: None,
                    media_kind: MediaKind::Image,
                    format: "jpeg".into(),
                    role: FileRole::Original,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: "exp1".into(),
                    partial_hash: None,
                    metadata: mk_meta("2026-10-01T10:00:00"),
                },
                UpsertFileInput {
                    storage_id: "ssd_hot".into(),
                    rel_path: "2026/IMG_0002.CR3".into(),
                    file_name: "IMG_0002.CR3".into(),
                    file_stem: "IMG_0002".into(),
                    ext: "cr3".into(),
                    byte_size: 41_000_000,
                    mtime_ns: 3,
                    ctime_ns: None,
                    media_kind: MediaKind::Raw,
                    format: "cr3".into(),
                    role: FileRole::Original,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: "raw2".into(),
                    partial_hash: None,
                    metadata: mk_meta("2026-10-01T10:05:00"),
                },
                UpsertFileInput {
                    storage_id: "ssd_hot".into(),
                    rel_path: "2026/Export/IMG_0002.JPG".into(),
                    file_name: "IMG_0002.JPG".into(),
                    file_stem: "IMG_0002".into(),
                    ext: "jpg".into(),
                    byte_size: 3_100_000,
                    mtime_ns: 4,
                    ctime_ns: None,
                    media_kind: MediaKind::Image,
                    format: "jpeg".into(),
                    role: FileRole::Original,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: "exp2".into(),
                    partial_hash: None,
                    metadata: mk_meta("2026-10-01T10:05:00"),
                },
            ],
            r_hot,
        )
        .unwrap();

        // Back up ONLY raw1 onto nas_bak
        db.upsert_scanned_batch(
            &[UpsertFileInput {
                storage_id: "nas_bak".into(),
                rel_path: "2026/IMG_0001.CR3".into(),
                file_name: "IMG_0001.CR3".into(),
                file_stem: "IMG_0001".into(),
                ext: "cr3".into(),
                byte_size: 40_000_000,
                mtime_ns: 1,
                ctime_ns: None,
                media_kind: MediaKind::Raw,
                format: "cr3".into(),
                role: FileRole::Backup,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: "raw1".into(),
                partial_hash: None,
                metadata: mk_meta("2026-10-01T10:00:00"),
            }],
            r_bak,
        )
        .unwrap();

        // Link both exported JPEGs to their parent RAW assets (sets role = 'exported')
        let linked = db
            .link_derivative_jpegs(&DerivativeLinkOptions {
                dry_run: false,
                storage_id: Some("ssd_hot".into()),
                path_contains: Some("Export".into()),
                include_jpeg_to_jpeg: false,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(linked.linked_assets, 2);

        // Without skip_exported: exp1, raw2, exp2 are all candidates (3 items)
        let all_cands = db
            .select_sync_backup_candidates("nas_bak", "nas", None, None, false, false, None)
            .unwrap();
        assert_eq!(all_cands.len(), 3);

        // With skip_exported: exp1 is skipped (parent raw1 is backed up on nas),
        // while raw2 AND exp2 remain candidates (parent raw2 is NOT backed up yet — Fail Closed!)
        let filtered = db
            .select_sync_backup_candidates("nas_bak", "nas", None, None, false, true, None)
            .unwrap();
        let hashes: Vec<&str> = filtered.iter().map(|c| c.hash_hex.as_str()).collect();
        assert_eq!(hashes.len(), 2);
        assert!(hashes.contains(&"raw2"));
        assert!(hashes.contains(&"exp2"));
        assert!(!hashes.contains(&"exp1"));
    }

    #[test]
    fn link_derivatives_confidence_tiers_and_filtering_work() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("h1", "Host", "windows").unwrap();
        let hot = StorageConfig {
            id: "ssd_hot".into(),
            root: PathBuf::from(r"G:\Photos"),
            media: MediaType::Ssd,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("local".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: Some(10),
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&hot, "h1", StorageStatus::Online).unwrap();
        let run = db.start_scan_run("ssd_hot", "full").unwrap();

        let mk_meta = |ts: &str, subsec: Option<&str>, model: Option<&str>, serial: Option<&str>| {
            Some(ExtractedMetadata {
                extractor: "test".into(),
                captured_at: Some(ts.into()),
                captured_subsec: subsec.map(str::to_string),
                camera_make: Some("Canon".into()),
                camera_model: model.map(str::to_string),
                camera_serial: serial.map(str::to_string),
                ..Default::default()
            })
        };

        db.upsert_scanned_batch(
            &[
                // RAW 1: full EXIF (serial + subsec + model)
                UpsertFileInput {
                    storage_id: "ssd_hot".into(),
                    rel_path: "2026/IMG_0001.CR3".into(),
                    file_name: "IMG_0001.CR3".into(),
                    file_stem: "IMG_0001".into(),
                    ext: "cr3".into(),
                    byte_size: 40_000_000,
                    mtime_ns: 1,
                    ctime_ns: None,
                    media_kind: MediaKind::Raw,
                    format: "cr3".into(),
                    role: FileRole::Original,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: "r1".into(),
                    partial_hash: None,
                    metadata: mk_meta("2026-10-01T10:00:00", Some("12"), Some("EOS R5"), Some("0123456")),
                },
                // JPEG 1 (HIGH): serial + subsec + model + stem match
                UpsertFileInput {
                    storage_id: "ssd_hot".into(),
                    rel_path: "Export/IMG_0001_edit.jpg".into(),
                    file_name: "IMG_0001_edit.jpg".into(),
                    file_stem: "IMG_0001_edit".into(),
                    ext: "jpg".into(),
                    byte_size: 3_000_000,
                    mtime_ns: 2,
                    ctime_ns: None,
                    media_kind: MediaKind::Image,
                    format: "jpeg".into(),
                    role: FileRole::Original,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: "j1".into(),
                    partial_hash: None,
                    metadata: mk_meta("2026-10-01T10:00:00", Some("12"), Some("EOS R5"), Some("123456")),
                },
                // RAW 2: full EXIF
                UpsertFileInput {
                    storage_id: "ssd_hot".into(),
                    rel_path: "2026/IMG_0002.CR3".into(),
                    file_name: "IMG_0002.CR3".into(),
                    file_stem: "IMG_0002".into(),
                    ext: "cr3".into(),
                    byte_size: 40_000_000,
                    mtime_ns: 1,
                    ctime_ns: None,
                    media_kind: MediaKind::Raw,
                    format: "cr3".into(),
                    role: FileRole::Original,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: "r2".into(),
                    partial_hash: None,
                    metadata: mk_meta("2026-10-01T10:01:00", Some("34"), Some("EOS R5"), Some("0123456")),
                },
                // JPEG 2 (MEDIUM): serial & subsec stripped, model + stem match
                UpsertFileInput {
                    storage_id: "ssd_hot".into(),
                    rel_path: "Export/IMG_0002_web.jpg".into(),
                    file_name: "IMG_0002_web.jpg".into(),
                    file_stem: "IMG_0002_web".into(),
                    ext: "jpg".into(),
                    byte_size: 1_500_000,
                    mtime_ns: 2,
                    ctime_ns: None,
                    media_kind: MediaKind::Image,
                    format: "jpeg".into(),
                    role: FileRole::Original,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: "j2".into(),
                    partial_hash: None,
                    metadata: mk_meta("2026-10-01T10:01:00", None, Some("EOS R5"), None),
                },
                // RAW 3: full EXIF
                UpsertFileInput {
                    storage_id: "ssd_hot".into(),
                    rel_path: "2026/IMG_0003.CR3".into(),
                    file_name: "IMG_0003.CR3".into(),
                    file_stem: "IMG_0003".into(),
                    ext: "cr3".into(),
                    byte_size: 40_000_000,
                    mtime_ns: 1,
                    ctime_ns: None,
                    media_kind: MediaKind::Raw,
                    format: "cr3".into(),
                    role: FileRole::Original,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: "r3".into(),
                    partial_hash: None,
                    metadata: mk_meta("2026-10-01T10:02:00", Some("56"), Some("EOS R5"), Some("0123456")),
                },
                // JPEG 3 (LOW): serial, model, subsec all stripped; only timestamp + stem remain
                UpsertFileInput {
                    storage_id: "ssd_hot".into(),
                    rel_path: "Export/IMG_0003_sns.jpg".into(),
                    file_name: "IMG_0003_sns.jpg".into(),
                    file_stem: "IMG_0003_sns".into(),
                    ext: "jpg".into(),
                    byte_size: 800_000,
                    mtime_ns: 2,
                    ctime_ns: None,
                    media_kind: MediaKind::Image,
                    format: "jpeg".into(),
                    role: FileRole::Original,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: "j3".into(),
                    partial_hash: None,
                    metadata: mk_meta("2026-10-01T10:02:00", None, None, None),
                },
            ],
            run,
        )
        .unwrap();

        // Dry-run all: should classify 1 high, 1 medium, 1 low
        let all = db
            .plan_derivative_jpegs(&DerivativeLinkOptions {
                dry_run: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(all.linked_assets, 3);
        assert_eq!(all.by_confidence.get("high"), Some(&1));
        assert_eq!(all.by_confidence.get("medium"), Some(&1));
        assert_eq!(all.by_confidence.get("low"), Some(&1));

        let m1 = all.matches.iter().find(|m| m.derivative_path.contains("IMG_0001")).unwrap();
        assert_eq!(m1.confidence, DerivativeConfidence::High);
        assert!(m1.matched_signals.contains(&"serial".to_string()));
        assert!(m1.missing_signals.is_empty());

        let m2 = all.matches.iter().find(|m| m.derivative_path.contains("IMG_0002")).unwrap();
        assert_eq!(m2.confidence, DerivativeConfidence::Medium);
        assert!(m2.matched_signals.contains(&"model".to_string()));
        assert!(m2.missing_signals.contains(&"no-serial".to_string()));

        let m3 = all.matches.iter().find(|m| m.derivative_path.contains("IMG_0003")).unwrap();
        assert_eq!(m3.confidence, DerivativeConfidence::Low);
        assert!(m3.missing_signals.contains(&"no-serial".to_string()));
        assert!(m3.missing_signals.contains(&"no-model".to_string()));

        // Apply only `--min-confidence high`: links ONLY IMG_0001, leaves 2 filtered out
        let high_only = db
            .link_derivative_jpegs(&DerivativeLinkOptions {
                dry_run: false,
                min_confidence: DerivativeConfidence::High,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(high_only.linked_assets, 1);
        assert_eq!(high_only.filtered_by_confidence, 2);
        assert!(high_only.matches[0].derivative_path.contains("IMG_0001"));

        // Exact `--confidence low` preview shows ONLY IMG_0003 (IMG_0002 is filtered out)
        let low_only = db
            .plan_derivative_jpegs(&DerivativeLinkOptions {
                dry_run: true,
                exact_confidence: Some(DerivativeConfidence::Low),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(low_only.linked_assets, 1);
        assert_eq!(low_only.filtered_by_confidence, 1);
        assert!(low_only.matches[0].derivative_path.contains("IMG_0003"));

        // Evidence substring filter (e.g. "no-model" matches only IMG_0003; IMG_0002 is filtered_by_evidence)
        let ev_only = db
            .plan_derivative_jpegs(&DerivativeLinkOptions {
                dry_run: true,
                evidence_contains: Some("no-model".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(ev_only.linked_assets, 1);
        assert_eq!(ev_only.filtered_by_evidence, 1);
        assert!(ev_only.matches[0].derivative_path.contains("IMG_0003"));

        // Date range filter (`captured_from` / `captured_to`) works on EXIF captured_at regardless of path
        let in_year = db
            .plan_derivative_jpegs(&DerivativeLinkOptions {
                dry_run: true,
                captured_from: Some("2026".into()),
                captured_to: Some("2026".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(in_year.linked_assets, 2);

        let other_year = db
            .plan_derivative_jpegs(&DerivativeLinkOptions {
                dry_run: true,
                captured_from: Some("2006".into()),
                captured_to: Some("2006".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(other_year.linked_assets, 0);
        assert_eq!(other_year.scanned_jpeg_assets, 0);

        // Legacy Canon NNN_MMMM (e.g. `147_4703` vs `146_4698`) must be detected as conflicting frames,
        // while same frame (`147_4703_edit` vs `147_4703`) matches cleanly and `YYYY_MMDD` is ignored.
        assert!(has_conflicting_camera_frame_stems(["147_4703"], ["146_4698"]));
        assert!(!has_conflicting_camera_frame_stems(["147_4703_edit"], ["147_4703"]));
        assert_eq!(extract_dcf_camera_frame("2024_0501"), None);

        // Regression: `has_present_content_hash_on_storage` must use covering index seeks on both
        // `contents` and `files` (never full-scanning `files` per journal entry).
        assert!(db.has_present_content_hash_on_storage("ssd_hot", "r1").unwrap());
        assert!(!db.has_present_content_hash_on_storage("ssd_hot", "nonexistent").unwrap());
        let mut plan_stmt = db
            .conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT 1
                 FROM contents c
                 CROSS JOIN files f
                 WHERE c.hash_algo IN ('blake3', 'sha256')
                   AND c.hash_hex = ?2
                   AND f.presence = 'present'
                   AND f.content_id = c.id
                   AND f.storage_id = ?1
                 LIMIT 1",
            )
            .unwrap();
        let plan_lines: Vec<String> = plan_stmt
            .query_map(params!["ssd_hot", "r1"], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let plan_joined = plan_lines.join(" | ");
        assert!(
            plan_joined.contains("sqlite_autoindex_contents_1")
                && plan_joined.contains("idx_files_presence_content_storage")
                && !plan_joined.contains("SCAN "),
            "unexpected query plan: {plan_joined}"
        );
    }

    #[test]
    fn conflict_queries_use_covering_index_and_detect_same_path_mismatches() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("h1", "host1", "windows").unwrap();
        let s_hot = StorageConfig {
            id: "ssd_hot".into(),
            root: PathBuf::from("C:/photos"),
            media: MediaType::Nvme,
            tier: StorageTier::Hot,
            priority: Some(100),
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("pc".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        let s_bak1 = StorageConfig {
            id: "nas_bak1".into(),
            root: PathBuf::from("Z:/bak1"),
            media: MediaType::Nas,
            tier: StorageTier::Backup,
            priority: Some(10),
            access_mode: AccessMode::ReadOnly,
            backup_mode: BackupMode::External,
            failure_domain: Some("nas1".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        let s_bak2 = StorageConfig {
            id: "nas_bak2".into(),
            root: PathBuf::from("Y:/bak2"),
            media: MediaType::Nas,
            tier: StorageTier::Backup,
            priority: Some(10),
            access_mode: AccessMode::ReadOnly,
            backup_mode: BackupMode::External,
            failure_domain: Some("nas2".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&s_hot, "h1", StorageStatus::Online).unwrap();
        db.upsert_storage(&s_bak1, "h1", StorageStatus::Online).unwrap();
        db.upsert_storage(&s_bak2, "h1", StorageStatus::Online).unwrap();

        let mk_file = |storage_id: &str, rel_path: &str, hash: &str, size: u64| UpsertFileInput {
            storage_id: storage_id.into(),
            rel_path: rel_path.into(),
            file_name: rel_path.rsplit('/').next().unwrap_or(rel_path).into(),
            file_stem: "IMG_0001".into(),
            ext: "jpg".into(),
            byte_size: size,
            mtime_ns: 1_000,
            ctime_ns: None,
            media_kind: MediaKind::Image,
            format: "jpeg".into(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: None,
        };

        // 1. Conflicting same-path file between ssd_hot and nas_bak1
        // 2. Identical same-path file between ssd_hot and nas_bak1 (NOT a conflict)
        // 3. Backup-only conflict between nas_bak1 and nas_bak2 (excluded when managed_src_ids = ["ssd_hot"])
        let run1 = db.start_scan_run("ssd_hot", "full").unwrap();
        db.upsert_scanned_batch(
            &[
                mk_file("ssd_hot", "2026/A/IMG_0001.JPG", "hash_hot_v1", 1000),
                mk_file("ssd_hot", "2026/B/IMG_0002.JPG", "hash_same", 2000),
            ],
            run1,
        )
        .unwrap();
        let run2 = db.start_scan_run("nas_bak1", "full").unwrap();
        db.upsert_scanned_batch(
            &[
                mk_file("nas_bak1", "2026/A/IMG_0001.JPG", "hash_bak_v2", 5000),
                mk_file("nas_bak1", "2026/B/IMG_0002.JPG", "hash_same", 2000),
                mk_file("nas_bak1", "2025/C/IMG_0003.JPG", "hash_bak1_only", 3000),
            ],
            run2,
        )
        .unwrap();
        let run3 = db.start_scan_run("nas_bak2", "full").unwrap();
        db.upsert_scanned_batch(
            &[mk_file("nas_bak2", "2025/C/IMG_0003.JPG", "hash_bak2_only", 3500)],
            run3,
        )
        .unwrap();

        // Verify list_all_managed_conflicts
        let all = db
            .list_all_managed_conflicts(&["ssd_hot"], None)
            .unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].0.storage_id, "ssd_hot");
        assert_eq!(all[0].1.storage_id, "nas_bak1");
        assert_eq!(all[0].0.rel_path, "2026/A/IMG_0001.JPG");

        // Case-insensitive path_prefix filter
        let pfx_hit = db
            .list_all_managed_conflicts(&["ssd_hot"], Some("2026/a/"))
            .unwrap();
        assert_eq!(pfx_hit.len(), 1);
        let pfx_miss = db
            .list_all_managed_conflicts(&["ssd_hot"], Some("2026/b/"))
            .unwrap();
        assert_eq!(pfx_miss.len(), 0);

        // Verify list_same_path_conflicts
        let same = db
            .list_same_path_conflicts("ssd_hot", "nas_bak1", None)
            .unwrap();
        assert_eq!(same.len(), 1);
        assert_eq!(same[0].0.byte_size, 1000);
        assert_eq!(same[0].1.byte_size, 5000);

        // Verify EXPLAIN QUERY PLAN uses the v8 covering index without temp B-tree for GROUP BY
        let mut plan_stmt = db
            .conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 WITH conflict_paths AS (
                     SELECT rel_path
                     FROM files
                     WHERE presence = 'present'
                       AND content_id IS NOT NULL
                     GROUP BY rel_path
                     HAVING MIN(content_id) != MAX(content_id)
                 )
                 SELECT cp.rel_path FROM conflict_paths cp",
            )
            .unwrap();
        let plan_lines: Vec<String> = plan_stmt
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let plan_joined = plan_lines.join(" | ");
        assert!(
            plan_joined.contains("COVERING INDEX idx_files_presence_rel_path_storage_content")
                && !plan_joined.contains("USE TEMP B-TREE FOR GROUP BY"),
            "expected covering index scan without temp B-tree, got: {plan_joined}"
        );
    }

    #[test]
    fn links_lightroom_enhanced_dng_derivatives_and_preserves_native_dng() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("h1", "Host", "windows").unwrap();
        let hot = StorageConfig {
            id: "ssd_hot".into(),
            root: PathBuf::from("I:/Pictures"),
            media: MediaType::Nvme,
            tier: StorageTier::Hot,
            priority: Some(100),
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("pc".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&hot, "h1", StorageStatus::Online).unwrap();

        let mk = |rel: &str, stem: &str, ext: &str, fmt: &str, hash: &str, cap: &str, sub: &str| {
            UpsertFileInput {
                storage_id: "ssd_hot".into(),
                rel_path: rel.into(),
                file_name: format!("{stem}.{ext}"),
                file_stem: stem.into(),
                ext: ext.into(),
                byte_size: 40_000_000,
                mtime_ns: 1_700_000_000_000_000_000,
                ctime_ns: None,
                media_kind: MediaKind::Raw,
                format: fmt.into(),
                role: FileRole::Original,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: hash.into(),
                partial_hash: None,
                metadata: Some(ExtractedMetadata {
                    captured_at: Some(cap.into()),
                    captured_subsec: Some(sub.into()),
                    camera_model: Some("Canon EOS R5".into()),
                    ..Default::default()
                }),
            }
        };

        let r = db.start_scan_run("ssd_hot", "full").unwrap();
        db.upsert_scanned_batch(
            &[
                // 1) Japanese Lightroom AI Denoise DNG (`-強化-NR`) alongside CR3 original
                mk(
                    "2024/2024_12_08/100EOSR5/1M5A9604.CR3",
                    "1M5A9604",
                    "cr3",
                    "cr3",
                    "h_cr3_9604",
                    "2024-12-08T10:11:12",
                    "42",
                ),
                mk(
                    "2024/2024_12_08/100EOSR5/1M5A9604-強化-NR.dng",
                    "1M5A9604-強化-NR",
                    "dng",
                    "dng",
                    "h_dng_9604_nr",
                    "2024-12-08T10:11:12",
                    "42",
                ),
                // 2) English Lightroom Super Resolution DNG (`-Enhanced-SR`) alongside CR3 original
                mk(
                    "2024/2024_12_08/100EOSR5/1M5A9605.CR3",
                    "1M5A9605",
                    "cr3",
                    "cr3",
                    "h_cr3_9605",
                    "2024-12-08T10:12:00",
                    "15",
                ),
                mk(
                    "2024/2024_12_08/100EOSR5/1M5A9605-Enhanced-SR.dng",
                    "1M5A9605-Enhanced-SR",
                    "dng",
                    "dng",
                    "h_dng_9605_sr",
                    "2024-12-08T10:12:00",
                    "15",
                ),
                // 3) Native camera DNG original + its Japanese Enhanced-NR DNG
                mk(
                    "2024/2024_12_08/Leica/L1000001.DNG",
                    "L1000001",
                    "dng",
                    "dng",
                    "h_leica_orig",
                    "2024-12-08T11:00:00",
                    "01",
                ),
                mk(
                    "2024/2024_12_08/Leica/L1000001-強化-NR.dng",
                    "L1000001-強化-NR",
                    "dng",
                    "dng",
                    "h_leica_nr",
                    "2024-12-08T11:00:00",
                    "01",
                ),
                // 4) Standalone native DNG with no other RAW -> must stay untouched original!
                mk(
                    "2024/2024_12_08/Leica/L1000002.DNG",
                    "L1000002",
                    "dng",
                    "dng",
                    "h_leica_solo",
                    "2024-12-08T11:05:00",
                    "02",
                ),
            ],
            r,
        )
        .unwrap();

        // Leading-slash `--path /2024/` works identically in `derivatives` and `duplicates`
        assert!(matches_rel_path_filter("2024/2024_12_08/a.dng", None, Some("/2024/")));
        assert!(!matches_rel_path_filter("old/2024/a.dng", None, Some("/2024/")));
        assert!(matches_rel_path_filter("old/2024/a.dng", None, Some("2024/")));

        let report = db
            .link_derivative_jpegs(&DerivativeLinkOptions {
                path_contains: Some("/2024/".into()),
                dry_run: false,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(report.linked_assets, 3);
        assert!(report
            .matches
            .iter()
            .all(|m| m.confidence == DerivativeConfidence::High));
        assert!(report
            .matches
            .iter()
            .any(|m| m.derivative_path.ends_with("1M5A9604-強化-NR.dng")
                && m.target_path.ends_with("1M5A9604.CR3")));
        assert!(report
            .matches
            .iter()
            .any(|m| m.derivative_path.ends_with("1M5A9605-Enhanced-SR.dng")
                && m.target_path.ends_with("1M5A9605.CR3")));
        assert!(report
            .matches
            .iter()
            .any(|m| m.derivative_path.ends_with("L1000001-強化-NR.dng")
                && m.target_path.ends_with("L1000001.DNG")));

        // Standalone native DNG remains an independent original!
        let solo = db
            .find(&FindFilter {
                path_contains: Some("L1000002".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(solo.len(), 1);
        assert_eq!(solo[0].role, "original");
    }

    #[test]
    fn path_wildcards_and_regex_work_consistently_across_sql_and_rust() {
        // 1. Rust matcher unit assertions: wildcards (*, ?), leading-slash anchor, and regex
        assert!(matches_rel_path_filter(
            "2025/2025_05_04/1M5A4235-強化-NR.dng",
            None,
            Some("/2025/*.dng")
        ));
        assert!(!matches_rel_path_filter(
            "2025/2025_05_04/1M5A4235-強化-NR.dng.xmp",
            None,
            Some("/2025/*.dng")
        ));
        assert!(!matches_rel_path_filter(
            "old/2025/1M5A4235.dng",
            None,
            Some("/2025/*.dng")
        ));
        assert!(matches_rel_path_filter(
            "2011/2011_09_17/_MG_3822.CR2",
            None,
            Some("_MG_382?.cr2")
        ));
        assert!(matches_rel_path_filter(
            "2025/2025_05_04/1M5A4235.CR3",
            None,
            Some("/2025/*/")
        ));

        let re_ci = compile_path_regex(r"^2025/.*-強化-.*\.dng$").unwrap();
        assert!(matches_rel_path_filter_with_regex(
            "2025/2025_05_04/1M5A4235-強化-NR.DNG",
            None,
            None,
            Some(&re_ci)
        ));
        let re_cs = compile_path_regex(r"(?-i)\.CR3$").unwrap();
        assert!(matches_rel_path_filter_with_regex(
            "2025/2025_05_04/1M5A4235.CR3",
            None,
            None,
            Some(&re_cs)
        ));
        assert!(!matches_rel_path_filter_with_regex(
            "2025/2025_05_04/1M5A4235.cr3",
            None,
            None,
            Some(&re_cs)
        ));
        assert!(compile_path_regex("[unclosed").is_err());

        // 2. SQLite `find` with wildcard `--path` and `--path-regex` (REGEXP scalar function)
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("h1", "Host", "windows").unwrap();
        let st = StorageConfig {
            id: "ssd_hot".into(),
            root: PathBuf::from("I:/Pictures"),
            media: MediaType::Nvme,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("pc-1".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&st, "h1", StorageStatus::Online).unwrap();

        let samples = [
            ("2025/2025_05_04/1M5A4235.CR3", "1M5A4235", ".cr3", "cr3", "h1"),
            ("2025/2025_05_04/1M5A4235-強化-NR.dng", "1M5A4235-強化-NR", ".dng", "dng", "h2"),
            ("2011/2011_09_17/_MG_3822.CR2", "_MG_3822", ".cr2", "cr2", "h3"),
            ("2011/2011_09_17/_MG_3823.cr2", "_MG_3823", ".cr2", "cr2", "h4"),
        ];
        let batch: Vec<UpsertFileInput> = samples
            .into_iter()
            .map(|(rel, stem, ext, fmt, hash)| UpsertFileInput {
                storage_id: "ssd_hot".to_string(),
                rel_path: rel.to_string(),
                file_name: rel.rsplit('/').next().unwrap().to_string(),
                file_stem: stem.to_string(),
                ext: ext.to_string(),
                byte_size: 1000,
                mtime_ns: 1_700_000_000,
                ctime_ns: None,
                media_kind: MediaKind::Raw,
                format: fmt.to_string(),
                role: FileRole::Original,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: hash.to_string(),
                partial_hash: None,
                metadata: None,
            })
            .collect();
        let run_id = db.start_scan_run("ssd_hot", "full").unwrap();
        db.upsert_scanned_batch(&batch, run_id).unwrap();

        let wc = db
            .find(&FindFilter {
                path_contains: Some("/2025/*.dng".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(wc.len(), 1);
        assert_eq!(wc[0].rel_path, "2025/2025_05_04/1M5A4235-強化-NR.dng");

        let qmark = db
            .find(&FindFilter {
                path_contains: Some("_MG_382?.CR2".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(qmark.len(), 2);

        let rx_ci = db
            .find(&FindFilter {
                path_regex: Some(r"_MG_382[23]\.cr2$".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rx_ci.len(), 2);

        let rx_cs = db
            .find(&FindFilter {
                path_regex: Some(r"(?-i)_MG_382[23]\.CR2$".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rx_cs.len(), 1);
        assert_eq!(rx_cs[0].rel_path, "2011/2011_09_17/_MG_3822.CR2");

        // Invalid regex must fail closed
        assert!(db
            .find(&FindFilter {
                path_regex: Some("[invalid".into()),
                ..Default::default()
            })
            .is_err());
    }

    #[test]
    fn find_duplicates_subquery_uses_covering_index() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("dup_plan.db")).unwrap();

        let sql = "EXPLAIN QUERY PLAN \
                   SELECT f2.content_id \
                   FROM files f2 \
                   WHERE f2.presence = 'present' \
                     AND f2.content_id IS NOT NULL \
                     AND f2.storage_id = ? \
                   GROUP BY f2.content_id HAVING COUNT(*) > 1";
        let mut stmt = db.conn.prepare(sql).unwrap();
        let plan: Vec<String> = stmt
            .query_map(["hdd_archive_f"], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let joined = plan.join(" | ");
        assert!(
            joined.contains("COVERING INDEX idx_files_presence_content_storage"),
            "expected covering index scan in query plan, got: {joined}"
        );
        assert!(
            !joined.contains("USE TEMP B-TREE"),
            "expected no temp B-tree for GROUP BY content_id, got: {joined}"
        );
    }

    #[test]
    fn thm_sidecar_prefers_camera_original_and_fails_closed_when_ambiguous() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("pc", "PC", "windows").unwrap();
        let archive = StorageConfig {
            id: "hdd_archive".into(),
            root: PathBuf::from(r"F:\Photos"),
            media: MediaType::Hdd,
            tier: StorageTier::Archive,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("pc-hdd".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&archive, "pc", StorageStatus::Online).unwrap();
        let run1 = db.start_scan_run(&archive.id, "full").unwrap();

        let mk = |rel: &str,
                  name: &str,
                  stem: &str,
                  ext: &str,
                  kind: MediaKind,
                  fmt: &str,
                  role: FileRole,
                  hash: &str| UpsertFileInput {
            storage_id: archive.id.clone(),
            rel_path: rel.into(),
            file_name: name.into(),
            file_stem: stem.into(),
            ext: ext.into(),
            byte_size: 4096,
            mtime_ns: 1_700_000_000_000_000_000,
            ctime_ns: None,
            media_kind: kind,
            format: fmt.into(),
            role,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: None,
        };

        // Case 1: MVI_4687.THM ingested BEFORE parents, with both MVI_4687.MOV and MVI_4687.mp4
        // Case 2: MVI_5000.MOV + MVI_5000.mp4 ingested BEFORE MVI_5000.THM (in-batch resolution)
        // Case 3: MVI_6000.MOV + MVI_6000.AVI + MVI_6000.THM (two camera-originals -> Fail Closed!)
        // Case 4: MVI_7000.MOV + MVI_7000.mp4 + MVI_7000.xmp (.xmp stays Fail Closed!)
        // Case 5: MVI_8000.mp4 + MVI_8000.THM (standalone mp4 -> links cleanly)
        // Case 6: CRW_9000.CRW + unpaired CRW_9000.JPG + CRW_9000.THM (.THM prefers RAW)
        let batch = vec![
            mk("2012/2012_02_12/movie/MVI_4687.THM", "MVI_4687.THM", "MVI_4687", ".thm", MediaKind::Other, "thm", FileRole::Sidecar, "h_thm_4687"),
            mk("2012/2012_02_12/movie/MVI_4687.MOV", "MVI_4687.MOV", "MVI_4687", ".mov", MediaKind::Video, "mov", FileRole::Original, "h_mov_4687"),
            mk("2012/2012_02_12/movie/MVI_4687.mp4", "MVI_4687.mp4", "MVI_4687", ".mp4", MediaKind::Video, "mp4", FileRole::Original, "h_mp4_4687"),

            mk("2012/2012_02_12/movie/MVI_5000.MOV", "MVI_5000.MOV", "MVI_5000", ".mov", MediaKind::Video, "mov", FileRole::Original, "h_mov_5000"),
            mk("2012/2012_02_12/movie/MVI_5000.mp4", "MVI_5000.mp4", "MVI_5000", ".mp4", MediaKind::Video, "mp4", FileRole::Original, "h_mp4_5000"),
            mk("2012/2012_02_12/movie/MVI_5000.THM", "MVI_5000.THM", "MVI_5000", ".thm", MediaKind::Other, "thm", FileRole::Sidecar, "h_thm_5000"),

            mk("2012/2012_02_12/movie/MVI_6000.MOV", "MVI_6000.MOV", "MVI_6000", ".mov", MediaKind::Video, "mov", FileRole::Original, "h_mov_6000"),
            mk("2012/2012_02_12/movie/MVI_6000.AVI", "MVI_6000.AVI", "MVI_6000", ".avi", MediaKind::Video, "avi", FileRole::Original, "h_avi_6000"),
            mk("2012/2012_02_12/movie/MVI_6000.THM", "MVI_6000.THM", "MVI_6000", ".thm", MediaKind::Other, "thm", FileRole::Sidecar, "h_thm_6000"),

            mk("2012/2012_02_12/movie/MVI_7000.MOV", "MVI_7000.MOV", "MVI_7000", ".mov", MediaKind::Video, "mov", FileRole::Original, "h_mov_7000"),
            mk("2012/2012_02_12/movie/MVI_7000.mp4", "MVI_7000.mp4", "MVI_7000", ".mp4", MediaKind::Video, "mp4", FileRole::Original, "h_mp4_7000"),
            mk("2012/2012_02_12/movie/MVI_7000.xmp", "MVI_7000.xmp", "MVI_7000", ".xmp", MediaKind::Other, "xmp", FileRole::Sidecar, "h_xmp_7000"),

            mk("2012/2012_02_12/movie/MVI_8000.mp4", "MVI_8000.mp4", "MVI_8000", ".mp4", MediaKind::Video, "mp4", FileRole::Original, "h_mp4_8000"),
            mk("2012/2012_02_12/movie/MVI_8000.THM", "MVI_8000.THM", "MVI_8000", ".thm", MediaKind::Other, "thm", FileRole::Sidecar, "h_thm_8000"),

            mk("2004/2004_05_01/CRW_9000.CRW", "CRW_9000.CRW", "CRW_9000", ".crw", MediaKind::Raw, "crw", FileRole::Original, "h_crw_9000"),
            mk("2004/2004_05_01/CRW_9000.JPG", "CRW_9000.JPG", "CRW_9000", ".jpg", MediaKind::Image, "jpeg", FileRole::Original, "h_jpg_9000"),
            mk("2004/2004_05_01/CRW_9000.THM", "CRW_9000.THM", "CRW_9000", ".thm", MediaKind::Other, "thm", FileRole::Sidecar, "h_thm_9000"),
        ];
        db.upsert_scanned_batch(&batch, run1).unwrap();

        let aid_of = |db: &Database, rel: &str| -> Option<i64> {
            db.conn
                .query_row(
                    "SELECT asset_id FROM files WHERE rel_path = ?1",
                    params![rel],
                    |r| r.get(0),
                )
                .unwrap()
        };

        // In-batch resolution already linked MVI_5000.THM -> MVI_5000.MOV, MVI_8000.THM -> MVI_8000.mp4, CRW_9000.THM -> CRW_9000.CRW
        assert_eq!(
            aid_of(&db, "2012/2012_02_12/movie/MVI_5000.THM"),
            aid_of(&db, "2012/2012_02_12/movie/MVI_5000.MOV")
        );
        assert_ne!(
            aid_of(&db, "2012/2012_02_12/movie/MVI_5000.THM"),
            aid_of(&db, "2012/2012_02_12/movie/MVI_5000.mp4")
        );
        assert_eq!(
            aid_of(&db, "2012/2012_02_12/movie/MVI_8000.THM"),
            aid_of(&db, "2012/2012_02_12/movie/MVI_8000.mp4")
        );
        assert_eq!(
            aid_of(&db, "2004/2004_05_01/CRW_9000.THM"),
            aid_of(&db, "2004/2004_05_01/CRW_9000.CRW")
        );
        // MVI_4687.THM was ingested before its parents -> still NULL until link_sidecar_files runs
        assert_eq!(aid_of(&db, "2012/2012_02_12/movie/MVI_4687.THM"), None);

        // Post-scan link_sidecar_files links MVI_4687.THM -> MVI_4687.MOV, while keeping MVI_6000.THM & MVI_7000.xmp NULL
        let rep = db.link_sidecar_files(&archive.id).unwrap();
        assert_eq!(rep.linked, 1);
        assert_eq!(rep.unmatched_or_ambiguous, 2);

        assert_eq!(
            aid_of(&db, "2012/2012_02_12/movie/MVI_4687.THM"),
            aid_of(&db, "2012/2012_02_12/movie/MVI_4687.MOV")
        );
        assert_eq!(aid_of(&db, "2012/2012_02_12/movie/MVI_6000.THM"), None);
        assert_eq!(aid_of(&db, "2012/2012_02_12/movie/MVI_7000.xmp"), None);
    }

    #[test]
    fn video_derivatives_link_transcoded_mp4_to_original_mov_and_unlink_cleanly() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("pc", "PC", "windows").unwrap();
        let archive = StorageConfig {
            id: "hdd_archive".into(),
            root: PathBuf::from(r"F:\Photos"),
            media: MediaType::Hdd,
            tier: StorageTier::Archive,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("pc-hdd".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&archive, "pc", StorageStatus::Online).unwrap();
        let run1 = db.start_scan_run(&archive.id, "full").unwrap();

        let mk_vid = |rel: &str,
                      name: &str,
                      stem: &str,
                      ext: &str,
                      fmt: &str,
                      size: u64,
                      hash: &str,
                      captured_at: Option<&str>,
                      duration_ms: Option<i64>,
                      fps: Option<f64>| UpsertFileInput {
            storage_id: archive.id.clone(),
            rel_path: rel.into(),
            file_name: name.into(),
            file_stem: stem.into(),
            ext: ext.into(),
            byte_size: size,
            mtime_ns: 1_700_000_000_000_000_000,
            ctime_ns: None,
            media_kind: MediaKind::Video,
            format: fmt.into(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: Some(ExtractedMetadata {
                extractor: "test".into(),
                captured_at: captured_at.map(str::to_string),
                duration_ms,
                fps,
                ..Default::default()
            }),
        };

        let batch = vec![
            // Pair A: same dir, transcoded .mp4 lost captured_at (NULL) but has compatible duration_ms
            mk_vid("2012/2012_02_12/movie/MVI_4687.MOV", "MVI_4687.MOV", "MVI_4687", ".mov", "mov", 50_000_000, "h_mov_4687", Some("2012-02-12T14:30:00"), Some(15_200), Some(29.97)),
            mk_vid("2012/2012_02_12/movie/MVI_4687.mp4", "MVI_4687.mp4", "MVI_4687", ".mp4", "mp4", 12_000_000, "h_mp4_4687", None, Some(15_400), Some(29.97)),
            UpsertFileInput {
                storage_id: archive.id.clone(),
                rel_path: "2012/2012_02_12/movie/MVI_4687.xmp".into(),
                file_name: "MVI_4687.xmp".into(),
                file_stem: "MVI_4687".into(),
                ext: ".xmp".into(),
                byte_size: 512,
                mtime_ns: 1_700_000_000_000_000_000,
                ctime_ns: None,
                media_kind: MediaKind::Other,
                format: "xmp".into(),
                role: FileRole::Sidecar,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: "h_xmp_4687".into(),
                partial_hash: None,
                metadata: None,
            },

            // Pair B: cross-dir export with exact captured_at + duration -> High confidence
            mk_vid("2015/2015_08_01/MVI_1001.MOV", "MVI_1001.MOV", "MVI_1001", ".mov", "mov", 80_000_000, "h_mov_1001", Some("2015-08-01T11:00:00"), Some(30_000), Some(59.94)),
            mk_vid("Export/MVI_1001_web.mp4", "MVI_1001_web.mp4", "MVI_1001_web", ".mp4", "mp4", 10_000_000, "h_mp4_1001", Some("2015-08-01T11:00:00"), Some(30_100), Some(29.97)),

            // Non-match C: incompatible duration (60s vs 5s) must NOT link
            mk_vid("2012/2012_02_12/movie/MVI_9999.MOV", "MVI_9999.MOV", "MVI_9999", ".mov", "mov", 90_000_000, "h_mov_9999", Some("2012-02-12T15:00:00"), Some(60_000), Some(29.97)),
            mk_vid("2012/2012_02_12/movie/MVI_9999.mp4", "MVI_9999.mp4", "MVI_9999", ".mp4", "mp4", 3_000_000, "h_mp4_9999", None, Some(5_000), Some(29.97)),
        ];
        db.upsert_scanned_batch(&batch, run1).unwrap();

        let aid_of = |db: &Database, rel: &str| -> Option<i64> {
            db.conn
                .query_row("SELECT asset_id FROM files WHERE rel_path = ?1", params![rel], |r| r.get(0))
                .unwrap()
        };
        let mov_4687_aid = aid_of(&db, "2012/2012_02_12/movie/MVI_4687.MOV").unwrap();
        let mp4_4687_aid = aid_of(&db, "2012/2012_02_12/movie/MVI_4687.mp4").unwrap();
        assert_ne!(mov_4687_aid, mp4_4687_aid);
        // .xmp is initially NULL because MOV and mp4 have different asset_ids
        assert_eq!(aid_of(&db, "2012/2012_02_12/movie/MVI_4687.xmp"), None);

        // --raw-only (include_video_to_video = false) must skip video derivatives
        let raw_only_plan = db
            .plan_derivative_jpegs(&DerivativeLinkOptions {
                dry_run: true,
                include_jpeg_to_jpeg: false,
                include_video_to_video: false,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(raw_only_plan.linked_assets, 0);

        // Date filter `--year 2012` should still match MVI_4687.mp4 via target's captured_at
        let year_2012_plan = db
            .plan_derivative_jpegs(&DerivativeLinkOptions {
                dry_run: true,
                captured_from: Some("2012".into()),
                captured_to: Some("2012".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(year_2012_plan.linked_assets, 1);
        assert_eq!(year_2012_plan.matches[0].target_asset_id, mov_4687_aid);
        assert_eq!(year_2012_plan.matches[0].derivative_asset_id, mp4_4687_aid);
        assert_eq!(year_2012_plan.matches[0].confidence, DerivativeConfidence::Medium);
        assert!(year_2012_plan.matches[0].evidence.starts_with("v2v:"));

        // Full link merges Pair A and Pair B, skips Non-match C, and auto-links MVI_4687.xmp!
        let link_rep = db
            .link_derivative_jpegs(&DerivativeLinkOptions::default())
            .unwrap();
        assert_eq!(link_rep.linked_assets, 2);
        assert_eq!(aid_of(&db, "2012/2012_02_12/movie/MVI_4687.mp4"), Some(mov_4687_aid));
        assert_eq!(aid_of(&db, "2012/2012_02_12/movie/MVI_4687.xmp"), Some(mov_4687_aid));
        assert_eq!(
            aid_of(&db, "Export/MVI_1001_web.mp4"),
            aid_of(&db, "2015/2015_08_01/MVI_1001.MOV")
        );
        assert_ne!(
            aid_of(&db, "2012/2012_02_12/movie/MVI_9999.MOV"),
            aid_of(&db, "2012/2012_02_12/movie/MVI_9999.mp4")
        );

        // Verify role = 'exported' on linked mp4 and unlink restores duration_ms / fps
        let (mp4_fid, mp4_role): (i64, String) = db
            .conn
            .query_row(
                "SELECT id, role FROM files WHERE rel_path = '2012/2012_02_12/movie/MVI_4687.mp4'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(mp4_role, "exported");

        let (old_aid, new_aid, _, _) = db.unlink_derivative_file(mp4_fid).unwrap();
        assert_eq!(old_aid, mov_4687_aid);
        assert_ne!(new_aid, mov_4687_aid);
        let (dur, fps): (Option<i64>, Option<f64>) = db
            .conn
            .query_row(
                "SELECT duration_ms, fps FROM assets WHERE id = ?1",
                params![new_aid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(dur, Some(15_400));
        assert!((fps.unwrap() - 29.97).abs() < 0.01);
    }

    #[test]
    fn codex_pr41_unlink_multi_copy_refuses_single_and_moves_content_atomically() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("pc", "PC", "windows").unwrap();
        let archive = StorageConfig {
            id: "hdd_archive".into(),
            root: PathBuf::from(r"F:\Photos"),
            media: MediaType::Hdd,
            tier: StorageTier::Archive,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("pc-hdd".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        let nas = StorageConfig {
            id: "nas_backup".into(),
            root: PathBuf::from(r"\\nas\photos"),
            media: MediaType::Nas,
            tier: StorageTier::Backup,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::Managed,
            failure_domain: Some("nas-1".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&archive, "pc", StorageStatus::Online).unwrap();
        db.upsert_storage(&nas, "pc", StorageStatus::Online).unwrap();
        let run_a = db.start_scan_run(&archive.id, "full").unwrap();
        let run_n = db.start_scan_run(&nas.id, "full").unwrap();

        let mk_vid = |sid: &str, rel: &str, name: &str, ext: &str, fmt: &str, role: FileRole, hash: &str, ts: Option<&str>| UpsertFileInput {
            storage_id: sid.into(),
            rel_path: rel.into(),
            file_name: name.into(),
            file_stem: "MVI_4687".into(),
            ext: ext.into(),
            byte_size: 10_000_000,
            mtime_ns: 1_700_000_000_000_000_000,
            ctime_ns: None,
            media_kind: MediaKind::Video,
            format: fmt.into(),
            role,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: Some(ExtractedMetadata {
                extractor: "test".into(),
                captured_at: ts.map(str::to_string),
                duration_ms: Some(15_000),
                fps: Some(29.97),
                ..Default::default()
            }),
        };

        db.upsert_scanned_batch(
            &[
                mk_vid("hdd_archive", "2012/2012_02_12/movie/MVI_4687.MOV", "MVI_4687.MOV", ".mov", "mov", FileRole::Original, "h_mov", Some("2012-02-12T18:44:34")),
                mk_vid("hdd_archive", "2012/2012_02_12/movie/MVI_4687.mp4", "MVI_4687.mp4", ".mp4", "mp4", FileRole::Original, "h_mp4", None),
                UpsertFileInput {
                    storage_id: "hdd_archive".into(),
                    rel_path: "2012/2012_02_12/movie/MVI_4687.THM".into(),
                    file_name: "MVI_4687.THM".into(),
                    file_stem: "MVI_4687".into(),
                    ext: ".thm".into(),
                    byte_size: 4096,
                    mtime_ns: 1_700_000_000_000_000_000,
                    ctime_ns: None,
                    media_kind: MediaKind::Other,
                    format: "thm".into(),
                    role: FileRole::Sidecar,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: "h_thm".into(),
                    partial_hash: None,
                    metadata: None,
                },
            ],
            run_a,
        )
        .unwrap();
        db.upsert_scanned_batch(
            &[mk_vid("nas_backup", "2012/2012_02_12/movie/MVI_4687.mp4", "MVI_4687.mp4", ".mp4", "mp4", FileRole::Backup, "h_mp4", None)],
            run_n,
        )
        .unwrap();

        let link_rep = db.link_derivative_jpegs(&DerivativeLinkOptions::default()).unwrap();
        assert_eq!(link_rep.linked_assets, 1);

        let (mov_aid, mp4_a_fid, mp4_n_fid, mp4_cid): (i64, i64, i64, i64) = {
            let mov_aid: i64 = db.conn.query_row("SELECT asset_id FROM files WHERE rel_path LIKE '%MVI_4687.MOV'", [], |r| r.get(0)).unwrap();
            let (mp4_a_fid, mp4_cid): (i64, i64) = db.conn.query_row("SELECT id, content_id FROM files WHERE storage_id = 'hdd_archive' AND ext = '.mp4'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
            let mp4_n_fid: i64 = db.conn.query_row("SELECT id FROM files WHERE storage_id = 'nas_backup' AND ext = '.mp4'", [], |r| r.get(0)).unwrap();
            (mov_aid, mp4_a_fid, mp4_n_fid, mp4_cid)
        };

        // Single-file unlink must fail closed and report both affected copies
        let err = db.unlink_derivative_file(mp4_a_fid).unwrap_err().to_string();
        assert!(err.contains("--all-copies"), "expected --all-copies hint, got: {err}");
        assert!(err.contains(&format!("#{mp4_a_fid}")));
        assert!(err.contains(&format!("#{mp4_n_fid}")));

        // Content-unit unlink (`all_copies = true`) moves both MP4 copies atomically and keeps MOV + THM on mov_aid
        let res = db.unlink_derivative_file_with_scope(mp4_a_fid, true).unwrap();
        assert_eq!(res.old_asset_id, mov_aid);
        assert_ne!(res.new_asset_id, mov_aid);
        assert_eq!(res.affected_files.len(), 2);

        let distinct_mp4_assets: i64 = db.conn.query_row(
            "SELECT COUNT(DISTINCT asset_id) FROM files WHERE content_id = ?1",
            params![mp4_cid],
            |r| r.get(0),
        ).unwrap();
        assert_eq!(distinct_mp4_assets, 1);

        let (a_aid, a_role): (i64, String) = db.conn.query_row("SELECT asset_id, role FROM files WHERE id = ?1", params![mp4_a_fid], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        let (n_aid, n_role): (i64, String) = db.conn.query_row("SELECT asset_id, role FROM files WHERE id = ?1", params![mp4_n_fid], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(a_aid, res.new_asset_id);
        assert_eq!(a_role, "original");
        assert_eq!(n_aid, res.new_asset_id);
        assert_eq!(n_role, "backup");

        // MOV and THM stay untouched on the original MOV asset
        let mov_after: i64 = db.conn.query_row("SELECT asset_id FROM files WHERE ext = '.mov'", [], |r| r.get(0)).unwrap();
        let thm_after: i64 = db.conn.query_row("SELECT asset_id FROM files WHERE ext = '.thm'", [], |r| r.get(0)).unwrap();
        assert_eq!(mov_after, mov_aid);
        assert_eq!(thm_after, mov_aid);
    }

    #[test]
    fn codex_pr41_thm_cross_copy_conflict_defers_and_reports_details() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("pc", "PC", "windows").unwrap();
        let make_st = |id: &str| StorageConfig {
            id: id.into(),
            root: PathBuf::from(format!(r"\\nas\{id}")),
            media: MediaType::Nas,
            tier: StorageTier::Backup,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::Managed,
            failure_domain: Some(id.into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        let nas_a = make_st("nas_a");
        let nas_b = make_st("nas_b");
        db.upsert_storage(&nas_a, "pc", StorageStatus::Online).unwrap();
        db.upsert_storage(&nas_b, "pc", StorageStatus::Online).unwrap();
        let run_a = db.start_scan_run(&nas_a.id, "full").unwrap();
        let run_b = db.start_scan_run(&nas_b.id, "full").unwrap();

        let mk = |sid: &str, name: &str, ext: &str, kind: MediaKind, fmt: &str, role: FileRole, hash: &str, ts: Option<&str>| UpsertFileInput {
            storage_id: sid.into(),
            rel_path: format!("2012/2012_02_12/movie/{name}"),
            file_name: name.into(),
            file_stem: "MVI_4687".into(),
            ext: ext.into(),
            byte_size: 4096,
            mtime_ns: 1_700_000_000_000_000_000,
            ctime_ns: None,
            media_kind: kind,
            format: fmt.into(),
            role,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: if kind == MediaKind::Video {
                Some(ExtractedMetadata {
                    extractor: "test".into(),
                    captured_at: ts.map(str::to_string),
                    duration_ms: Some(15_000),
                    ..Default::default()
                })
            } else {
                None
            },
        };

        // nas_a has MP4 registered first (no MOV) -> THM links to mp4_aid
        db.upsert_scanned_batch(
            &[
                mk("nas_a", "MVI_4687.mp4", ".mp4", MediaKind::Video, "mp4", FileRole::Backup, "h_mp4", None),
                mk("nas_a", "MVI_4687.THM", ".thm", MediaKind::Other, "thm", FileRole::Sidecar, "h_thm", None),
            ],
            run_a,
        )
        .unwrap();

        let mp4_aid: i64 = db.conn.query_row("SELECT asset_id FROM files WHERE storage_id = 'nas_a' AND ext = '.mp4'", [], |r| r.get(0)).unwrap();
        let thm_a_aid: Option<i64> = db.conn.query_row("SELECT asset_id FROM files WHERE storage_id = 'nas_a' AND ext = '.thm'", [], |r| r.get(0)).unwrap();
        assert_eq!(thm_a_aid, Some(mp4_aid));

        // nas_b has MOV + MP4 + same-content THM -> THM candidate is mov_aid, which conflicts with nas_a's mp4_aid!
        db.upsert_scanned_batch(
            &[
                mk("nas_b", "MVI_4687.MOV", ".mov", MediaKind::Video, "mov", FileRole::Backup, "h_mov", Some("2012-02-12T18:44:34")),
                mk("nas_b", "MVI_4687.mp4", ".mp4", MediaKind::Video, "mp4", FileRole::Backup, "h_mp4", None),
                mk("nas_b", "MVI_4687.THM", ".thm", MediaKind::Other, "thm", FileRole::Sidecar, "h_thm", None),
            ],
            run_b,
        )
        .unwrap();

        let mov_aid: i64 = db.conn.query_row("SELECT asset_id FROM files WHERE storage_id = 'nas_b' AND ext = '.mov'", [], |r| r.get(0)).unwrap();
        let (thm_b_fid, thm_b_aid, thm_cid): (i64, Option<i64>, i64) = db.conn.query_row(
            "SELECT id, asset_id, content_id FROM files WHERE storage_id = 'nas_b' AND ext = '.thm'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).unwrap();
        // In-batch lookup deferred rather than splitting THM content across two Assets
        assert_eq!(thm_b_aid, None);

        // link_sidecar_files also defers and reports the exact conflict
        let rep = db.link_sidecar_files("nas_b").unwrap();
        assert_eq!(rep.linked, 0);
        assert_eq!(rep.conflicts.len(), 1);
        assert_eq!(rep.conflicts[0].file_id, thm_b_fid);
        assert_eq!(rep.conflicts[0].candidate_asset_id, mov_aid);
        assert_eq!(rep.conflicts[0].existing_asset_ids, vec![mp4_aid]);

        let distinct_thm_assets: i64 = db.conn.query_row(
            "SELECT COUNT(DISTINCT asset_id) FROM files WHERE content_id = ?1 AND asset_id IS NOT NULL",
            params![thm_cid],
            |r| r.get(0),
        ).unwrap();
        assert_eq!(distinct_thm_assets, 1);

        // Once video derivative linking merges mp4_aid -> mov_aid, both THM copies unify cleanly on mov_aid
        let link_rep = db.link_derivative_jpegs(&DerivativeLinkOptions::default()).unwrap();
        assert_eq!(link_rep.linked_assets, 1);
        let thm_a_after: Option<i64> = db.conn.query_row("SELECT asset_id FROM files WHERE storage_id = 'nas_a' AND ext = '.thm'", [], |r| r.get(0)).unwrap();
        let thm_b_after: Option<i64> = db.conn.query_row("SELECT asset_id FROM files WHERE storage_id = 'nas_b' AND ext = '.thm'", [], |r| r.get(0)).unwrap();
        assert_eq!(thm_a_after, Some(mov_aid));
        assert_eq!(thm_b_after, Some(mov_aid));
    }

    #[test]
    fn codex_pr41_derivative_merge_repoints_trash_records_and_rolls_back_on_failure() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("pc", "PC", "windows").unwrap();
        let archive = StorageConfig {
            id: "hdd_archive".into(),
            root: PathBuf::from(r"F:\Photos"),
            media: MediaType::Hdd,
            tier: StorageTier::Archive,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("pc-hdd".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        let hot = StorageConfig {
            id: "ssd_hot".into(),
            root: PathBuf::from(r"G:\Photos"),
            media: MediaType::Nvme,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("pc-ssd".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&archive, "pc", StorageStatus::Online).unwrap();
        db.upsert_storage(&hot, "pc", StorageStatus::Online).unwrap();
        let run_a = db.start_scan_run(&archive.id, "full").unwrap();
        let run_h = db.start_scan_run(&hot.id, "full").unwrap();

        let mk_vid = |sid: &str, name: &str, ext: &str, fmt: &str, hash: &str, ts: Option<&str>| UpsertFileInput {
            storage_id: sid.into(),
            rel_path: format!("2012/2012_02_12/movie/{name}"),
            file_name: name.into(),
            file_stem: "MVI_4687".into(),
            ext: ext.into(),
            byte_size: 10_000_000,
            mtime_ns: 1_700_000_000_000_000_000,
            ctime_ns: None,
            media_kind: MediaKind::Video,
            format: fmt.into(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: Some(ExtractedMetadata {
                extractor: "test".into(),
                captured_at: ts.map(str::to_string),
                duration_ms: Some(15_000),
                ..Default::default()
            }),
        };

        db.upsert_scanned_batch(
            &[
                mk_vid("hdd_archive", "MVI_4687.MOV", ".mov", "mov", "h_mov", Some("2012-02-12T18:44:34")),
                mk_vid("hdd_archive", "MVI_4687.mp4", ".mp4", "mp4", "h_mp4", None),
            ],
            run_a,
        )
        .unwrap();
        db.upsert_scanned_batch(
            &[mk_vid("ssd_hot", "MVI_4687.mp4", ".mp4", "mp4", "h_mp4", None)],
            run_h,
        )
        .unwrap();

        let mov_aid: i64 = db.conn.query_row("SELECT asset_id FROM files WHERE ext = '.mov'", [], |r| r.get(0)).unwrap();
        let (hot_mp4_fid, mp4_aid, mp4_cid): (i64, i64, i64) = db.conn.query_row(
            "SELECT id, asset_id, content_id FROM files WHERE storage_id = 'ssd_hot' AND ext = '.mp4'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).unwrap();

        // Trash the ssd_hot copy while keeping hdd_archive copy present
        let trash_id = db
            .commit_trash_record(
                &TrashRecordInput {
                    file_id: hot_mp4_fid,
                    asset_id: Some(mp4_aid),
                    content_id: mp4_cid,
                    orig_storage_id: "ssd_hot".into(),
                    orig_rel_path: "2012/2012_02_12/movie/MVI_4687.mp4".into(),
                    orig_role: "original".into(),
                    trash_path: ".wing-photovault-trash/1_MVI_4687.mp4".into(),
                    hash_algo: "blake3".into(),
                    hash_hex: "h_mp4".into(),
                    byte_size: 10_000_000,
                    reason: "test".into(),
                    is_last_copy: false,
                    expires_at: None,
                },
                None,
            )
            .unwrap();

        // Part A: Failure while re-pointing trash_records must roll back the entire merge transaction
        db.conn
            .execute_batch(
                "CREATE TEMP TRIGGER fail_trash_repoint
                 BEFORE UPDATE ON trash_records
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated trash repoint failure');
                 END;",
            )
            .unwrap();
        assert!(db.link_derivative_jpegs(&DerivativeLinkOptions::default()).is_err());
        let (arch_mp4_aid_after_fail, arch_mp4_role_after_fail): (i64, String) = db.conn.query_row(
            "SELECT asset_id, role FROM files WHERE storage_id = 'hdd_archive' AND ext = '.mp4'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(arch_mp4_aid_after_fail, mp4_aid);
        assert_eq!(arch_mp4_role_after_fail, "original");
        let trash_aid_after_fail: Option<i64> = db.conn.query_row(
            "SELECT asset_id FROM trash_records WHERE id = ?1",
            params![trash_id],
            |r| r.get(0),
        ).unwrap();
        assert_eq!(trash_aid_after_fail, Some(mp4_aid));

        // Part B: Drop trigger, merge succeeds, trash_records.asset_id is re-pointed to mov_aid (NOT NULL),
        // and restoring from trash attaches the restored file to mov_aid!
        db.conn.execute_batch("DROP TRIGGER temp.fail_trash_repoint;").unwrap();
        let link_rep = db.link_derivative_jpegs(&DerivativeLinkOptions::default()).unwrap();
        assert_eq!(link_rep.linked_assets, 1);

        let (trash_aid_after_merge, trash_orig_role_after_merge): (Option<i64>, String) = db.conn.query_row(
            "SELECT asset_id, orig_role FROM trash_records WHERE id = ?1",
            params![trash_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(trash_aid_after_merge, Some(mov_aid));
        assert_eq!(trash_orig_role_after_merge, "exported");
        let (hot_role_while_trashed, hot_presence_while_trashed): (String, String) = db.conn.query_row(
            "SELECT role, presence FROM files WHERE id = ?1",
            params![hot_mp4_fid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(hot_role_while_trashed, "trashed");
        assert_eq!(hot_presence_while_trashed, "missing");

        db.commit_trash_restore(trash_id, None).unwrap();
        let (restored_aid, restored_presence, restored_role): (Option<i64>, String, String) = db.conn.query_row(
            "SELECT asset_id, presence, role FROM files WHERE id = ?1",
            params![hot_mp4_fid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).unwrap();
        assert_eq!(restored_aid, Some(mov_aid));
        assert_eq!(restored_presence, "present");
        assert_eq!(restored_role, "exported");
        let trash_status_after: String = db.conn.query_row(
            "SELECT status FROM trash_records WHERE id = ?1",
            params![trash_id],
            |r| r.get(0),
        ).unwrap();
        assert_eq!(trash_status_after, "restored");
    }

    #[test]
    fn codex_pr41_derivative_merge_preserves_quarantine_and_unlink_restore_roles() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("pc", "PC", "windows").unwrap();
        let make_st = |id: &str, tier: StorageTier| StorageConfig {
            id: id.into(),
            root: PathBuf::from(format!(r"F:\{id}")),
            media: MediaType::Hdd,
            tier,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some(id.into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        let archive = make_st("hdd_archive", StorageTier::Archive);
        let hot = make_st("ssd_hot", StorageTier::Hot);
        db.upsert_storage(&archive, "pc", StorageStatus::Online).unwrap();
        db.upsert_storage(&hot, "pc", StorageStatus::Online).unwrap();
        let run_a = db.start_scan_run(&archive.id, "full").unwrap();
        let run_h = db.start_scan_run(&hot.id, "full").unwrap();

        let mk_vid = |sid: &str, name: &str, ext: &str, fmt: &str, hash: &str, ts: Option<&str>| UpsertFileInput {
            storage_id: sid.into(),
            rel_path: format!("2012/2012_02_12/movie/{name}"),
            file_name: name.into(),
            file_stem: "MVI_4687".into(),
            ext: ext.into(),
            byte_size: 10_000_000,
            mtime_ns: 1_700_000_000_000_000_000,
            ctime_ns: None,
            media_kind: MediaKind::Video,
            format: fmt.into(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: Some(ExtractedMetadata {
                extractor: "test".into(),
                captured_at: ts.map(str::to_string),
                duration_ms: Some(15_000),
                ..Default::default()
            }),
        };

        db.upsert_scanned_batch(
            &[
                mk_vid("hdd_archive", "MVI_4687.MOV", ".mov", "mov", "h_mov", Some("2012-02-12T18:44:34")),
                mk_vid("hdd_archive", "MVI_4687.mp4", ".mp4", "mp4", "h_mp4", None),
            ],
            run_a,
        )
        .unwrap();
        db.upsert_scanned_batch(
            &[mk_vid("ssd_hot", "MVI_4687.mp4", ".mp4", "mp4", "h_mp4", None)],
            run_h,
        )
        .unwrap();

        let mov_aid: i64 = db.conn.query_row("SELECT asset_id FROM files WHERE ext = '.mov'", [], |r| r.get(0)).unwrap();
        let arch_mp4_fid: i64 = db.conn.query_row("SELECT id FROM files WHERE storage_id = 'hdd_archive' AND ext = '.mp4'", [], |r| r.get(0)).unwrap();
        let (hot_mp4_fid, mp4_aid, mp4_cid): (i64, i64, i64) = db.conn.query_row(
            "SELECT id, asset_id, content_id FROM files WHERE storage_id = 'ssd_hot' AND ext = '.mp4'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).unwrap();

        // Quarantine the ssd_hot copy before linking
        let qid = db
            .commit_quarantine_record(&QuarantineRecordInput {
                file_id: hot_mp4_fid,
                asset_id: Some(mp4_aid),
                content_id: mp4_cid,
                orig_storage_id: "ssd_hot".into(),
                orig_rel_path: "2012/2012_02_12/movie/MVI_4687.mp4".into(),
                orig_role: "original".into(),
                quarantine_path: ".wing-photovault-quarantine/1_MVI_4687.mp4".into(),
                hash_algo: "blake3".into(),
                hash_hex: "h_mp4".into(),
                byte_size: 10_000_000,
                reason: "duplicate".into(),
            })
            .unwrap();

        // Link hdd_archive MP4 -> MOV: quarantined copy keeps role='quarantined', gets asset_id=mov_aid, orig_role='exported'
        let link_rep = db.link_derivative_jpegs(&DerivativeLinkOptions::default()).unwrap();
        assert_eq!(link_rep.linked_assets, 1);

        let (q_aid, q_orig_role): (Option<i64>, String) = db.conn.query_row(
            "SELECT asset_id, orig_role FROM quarantine_records WHERE id = ?1",
            params![qid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(q_aid, Some(mov_aid));
        assert_eq!(q_orig_role, "exported");
        let (f_aid, f_role, f_pres): (Option<i64>, String, String) = db.conn.query_row(
            "SELECT asset_id, role, presence FROM files WHERE id = ?1",
            params![hot_mp4_fid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).unwrap();
        assert_eq!(f_aid, Some(mov_aid));
        assert_eq!(f_role, "quarantined");
        assert_eq!(f_pres, "missing");

        // Restore from quarantine -> becomes present + exported on mov_aid
        db.commit_quarantine_restore(qid).unwrap();
        let (f_aid, f_role, f_pres): (Option<i64>, String, String) = db.conn.query_row(
            "SELECT asset_id, role, presence FROM files WHERE id = ?1",
            params![hot_mp4_fid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).unwrap();
        let q_status: String = db.conn.query_row("SELECT status FROM quarantine_records WHERE id = ?1", params![qid], |r| r.get(0)).unwrap();
        assert_eq!(f_aid, Some(mov_aid));
        assert_eq!(f_role, "exported");
        assert_eq!(f_pres, "present");
        assert_eq!(q_status, "restored");

        // Now quarantine ssd_hot copy again and unlink the content with `--all-copies`:
        // active quarantine record must re-point to new_asset_id AND restore orig_role back to 'original'
        let qid2 = db
            .commit_quarantine_record(&QuarantineRecordInput {
                file_id: hot_mp4_fid,
                asset_id: Some(mov_aid),
                content_id: mp4_cid,
                orig_storage_id: "ssd_hot".into(),
                orig_rel_path: "2012/2012_02_12/movie/MVI_4687.mp4".into(),
                orig_role: "exported".into(),
                quarantine_path: ".wing-photovault-quarantine/2_MVI_4687.mp4".into(),
                hash_algo: "blake3".into(),
                hash_hex: "h_mp4".into(),
                byte_size: 10_000_000,
                reason: "duplicate".into(),
            })
            .unwrap();

        let unlink_res = db.unlink_derivative_file_with_scope(arch_mp4_fid, true).unwrap();
        assert_ne!(unlink_res.new_asset_id, mov_aid);
        let (q2_aid, q2_orig_role): (Option<i64>, String) = db.conn.query_row(
            "SELECT asset_id, orig_role FROM quarantine_records WHERE id = ?1",
            params![qid2],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(q2_aid, Some(unlink_res.new_asset_id));
        assert_eq!(q2_orig_role, "original");

        db.commit_quarantine_restore(qid2).unwrap();
        let (f2_aid, f2_role, f2_pres): (Option<i64>, String, String) = db.conn.query_row(
            "SELECT asset_id, role, presence FROM files WHERE id = ?1",
            params![hot_mp4_fid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).unwrap();
        assert_eq!(f2_aid, Some(unlink_res.new_asset_id));
        assert_eq!(f2_role, "original");
        assert_eq!(f2_pres, "present");
    }
}
