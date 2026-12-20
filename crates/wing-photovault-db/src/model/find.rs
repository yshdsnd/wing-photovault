use super::*;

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
        let rest = trimmed.strip_prefix("v1:").ok_or_else(|| {
            "invalid cursor format: expected 'v1:<file_id>:<captured_at>'".to_string()
        })?;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingStatus {
    Known,
    Unverified,
    Lost,
    Eligible,
    Protected,
}

impl std::str::FromStr for MissingStatus {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim() {
            "known" => Ok(Self::Known),
            "unverified" => Ok(Self::Unverified),
            "lost" => Ok(Self::Lost),
            "eligible" => Ok(Self::Eligible),
            "protected" => Ok(Self::Protected),
            _ => Err("expected known, unverified, lost, eligible or protected"),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PruneMissingFilter {
    /// Match any copy or policy status before counting or limiting rows.
    pub statuses: Vec<MissingStatus>,
    pub include_unverified: bool,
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

#[derive(Debug, Clone, Default, Serialize)]
pub struct MissingSample {
    pub path: String,
    pub same_storage: Option<String>,
    pub other_storage: Option<String>,
    pub backup: Option<String>,
    pub offline_or_unverified: Option<String>,
    pub unverified_reason: Option<String>,
    pub protection: Option<String>,
    pub selected: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct PruneMissingReport {
    pub total_missing: u64,
    pub known_copy: u64,
    pub no_copy: u64,
    pub unverified_only: u64,
    pub protected_by_copy_policy: u64,
    pub selected: u64,
    pub samples: Vec<MissingSample>,
    pub dry_run: bool,
    pub matched_files: u64,
    pub skipped_quarantined: u64,
    pub deleted_files: u64,
    pub deleted_orphan_assets: u64,
    pub deleted_orphan_contents: u64,
    pub sample_paths: Vec<String>,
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
