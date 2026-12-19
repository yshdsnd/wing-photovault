use super::*;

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
