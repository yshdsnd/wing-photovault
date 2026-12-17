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


#[cfg(any(test, feature = "legacy-benchmarks"))]
impl Database {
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

    pub(super) fn coverage_storages(&self) -> DbResult<Vec<StorageCoverageStorage>> {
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

    pub(super) fn finish_coverage(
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

    pub(super) fn stats_with_status(&self, filter: &StatsFilter, st: StatusReport) -> DbResult<StatsReport> {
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

    pub(super) fn gear_buckets(&self, filter: &StatsFilter) -> DbResult<(Vec<BucketCount>, Vec<BucketCount>)> {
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


    pub(super) fn storage_stats(&self, with_counts: bool) -> DbResult<Vec<StorageStatsRow>> {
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

pub(super) fn append_stats_asset_where(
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


#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use wing_photovault_core::model::{AccessMode, BackupMode, MediaType, StorageTier};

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
}
