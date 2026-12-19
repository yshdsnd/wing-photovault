use super::*;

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
