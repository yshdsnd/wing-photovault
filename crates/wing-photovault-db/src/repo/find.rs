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

#[cfg(any(test, feature = "legacy-benchmarks"))]
const FIND_PROBE_ASSETS: i64 = 2048;

#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg(any(test, feature = "legacy-benchmarks"))]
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


#[cfg(any(test, feature = "legacy-benchmarks"))]
impl Database {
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

}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use wing_photovault_core::model::{AccessMode, BackupMode, MediaType, StorageTier};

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
}
