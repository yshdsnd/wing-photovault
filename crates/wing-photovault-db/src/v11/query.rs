//! D6: Schema v11 search (`find` / `find_page`), standard summaries (`status` / `coverage` / `stats`),
//! generation-checked `summary_cache` (direct `i64` UTC nanosecond writes, no temp triggers),
//! and Asset curation updates (`set_asset_hot_pinned`, rating, pick_status, favorite).
//!
//! Design contract: `docs/development/schema-v11.md` §D5・D6, `crates/wing-photovault-db/src/repo/workloads.rs` (B10-5).

use std::collections::{HashMap, HashSet};

use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::{de::DeserializeOwned, Serialize};
use wing_photovault_core::metadata::split_lens_extender;

use crate::error::{DbError, DbResult};
use crate::model::{
    BucketCount, FindCursor, FindFilter, FindPage, FindRow, StatsFilter, StatsReport,
    StatusReport, StorageCoverageReport, StorageCoverageSegment, StorageCoverageStorage,
    StorageStatsRow,
};
use crate::v11::assets::bump_v11_catalog_generation;
use crate::v11::schema::read_and_validate_catalog_generation;
use crate::v11::time::{format_utc_ns, now_utc_ns, parse_rfc3339_utc_input};
use crate::v11::V11Database;

const FIND_PROBE_ASSETS: i64 = 2048;

#[derive(Clone, Copy, PartialEq, Eq)]
enum FindSortMode {
    Added,
    Updated,
    Captured,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FindPlan<'a> {
    General,
    DatedPrefix,
    MatchingAssets,
    MatchingContents,
    ScanRoles,
    DateTail(&'a str),
}

#[derive(Default)]
struct Copies {
    files: i64,
    bytes: i64,
    locations: u64,
    domains: u64,
}

fn bits(mut mask: u64) -> impl Iterator<Item = usize> {
    std::iter::from_fn(move || {
        if mask == 0 {
            return None;
        }
        let i = mask.trailing_zeros() as usize;
        mask &= mask - 1;
        Some(i)
    })
}

fn overlay_host_observations(
    rows: &mut [StorageStatsRow],
    live_meta: &[(i64, StorageStatsRow)],
) {
    // Older v11 cache entries were written in priority order. Keep the v10
    // status/stats contract on cache hits too, without rewriting the cache.
    rows.sort_by(|a, b| a.storage_id.cmp(&b.storage_id));
    let by_id: HashMap<&str, &StorageStatsRow> = live_meta
        .iter()
        .map(|(_, s)| (s.storage_id.as_str(), s))
        .collect();
    for row in rows {
        if let Some(live) = by_id.get(row.storage_id.as_str()) {
            row.root_path = live.root_path.clone();
            row.status = live.status.clone();
            row.last_seen_at = live.last_seen_at.clone();
        }
    }
}

fn resolve_storage_key_opt(conn: &rusqlite::Connection, storage_id: &str) -> DbResult<Option<i64>> {
    conn.query_row(
        "SELECT storage_key FROM storage_config WHERE id = ?1",
        params![storage_id],
        |r| r.get(0),
    )
    .optional()
    .map_err(Into::into)
}

impl V11Database {
    /// Return all matching rows for `filter` (convenience wrapper around `find_page`).
    pub fn find(&self, filter: &FindFilter) -> DbResult<Vec<FindRow>> {
        Ok(self.find_page(filter)?.items)
    }

    /// Keyset-paginated search over v11 `files`, ordered by
    /// `COALESCE(a.captured_at, '') DESC, f.id ASC` (or `f.created_at DESC, f.id DESC` /
    /// `f.updated_at DESC, f.id DESC` when `cursor.is_none()` and `added_since`/`updated_since` is set).
    ///
    /// Resolves public `storage_id`s via `storage_config` and compares `added_since`/`updated_since`
    /// directly against v11 `i64` UTC nanosecond timestamps (no temp views or temp triggers).
    pub fn find_page(&self, filter: &FindFilter) -> DbResult<FindPage> {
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
                && filter
                    .presence
                    .as_deref()
                    .is_none_or(|p| p.eq_ignore_ascii_case("present"))
            {
                if filter
                    .cursor
                    .as_ref()
                    .is_some_and(|c| c.captured_at.is_empty())
                {
                    return self.query_find_page(filter, FindPlan::DateTail(""));
                }
                let page = self.query_find_page(filter, FindPlan::DatedPrefix)?;
                if page.has_more {
                    return Ok(page);
                }
                if let Some(cursor) = &filter.cursor {
                    let near_end: bool = self.conn.query_row(
                        "SELECT NOT EXISTS (
                            SELECT 1 FROM assets WHERE captured_at > '' AND captured_at <= ?1
                            LIMIT 1 OFFSET ?2
                         )",
                        params![cursor.captured_at, FIND_PROBE_ASSETS],
                        |row| row.get(0),
                    )?;
                    if near_end {
                        return self
                            .query_find_page(filter, FindPlan::DateTail(&cursor.captured_at));
                    }
                }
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
                    let prefer_assets = requires_asset
                        && self.conn.query_row(
                            "SELECT EXISTS (
                                SELECT 1 FROM contents INDEXED BY idx_contents_format
                                WHERE LOWER(format) = LOWER(?1) LIMIT 1 OFFSET ?2
                             )",
                            params![fmt, FIND_PROBE_ASSETS],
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
        // Resolve public storage IDs -> internal v11 storage_key upfront.
        let resolved_storage_key = match &filter.storage_id {
            Some(label) => match resolve_storage_key_opt(&self.conn, label)? {
                Some(k) => Some(k),
                None => {
                    return Ok(FindPage {
                        items: Vec::new(),
                        has_more: false,
                        next_cursor: None,
                    });
                }
            },
            None => None,
        };
        let mut on_storage_keys = Vec::with_capacity(filter.on_storages.len());
        for st in &filter.on_storages {
            let trimmed = st.trim();
            if trimmed.is_empty() {
                continue;
            }
            match resolve_storage_key_opt(&self.conn, trimmed)? {
                Some(k) => on_storage_keys.push(k),
                None => {
                    return Ok(FindPage {
                        items: Vec::new(),
                        has_more: false,
                        next_cursor: None,
                    });
                }
            }
        }
        let mut not_on_storage_keys = Vec::with_capacity(filter.not_on_storages.len());
        for st in &filter.not_on_storages {
            let trimmed = st.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(k) = resolve_storage_key_opt(&self.conn, trimmed)? {
                not_on_storage_keys.push(k);
            }
        }

        let added_since_ns = filter
            .added_since
            .as_deref()
            .map(parse_rfc3339_utc_input)
            .transpose()?;
        let updated_since_ns = filter
            .updated_since
            .as_deref()
            .map(parse_rfc3339_utc_input)
            .transpose()?;
        let sort_mode = if filter.added_since.is_some() {
            FindSortMode::Added
        } else if filter.updated_since.is_some() {
            FindSortMode::Updated
        } else {
            FindSortMode::Captured
        };

        let dated_probe = plan == FindPlan::DatedPrefix;
        let projection = "f.id, f.asset_id, a.public_id, sc.id, f.rel_path, f.role,
                    COALESCE(c.format, f.ext), f.byte_size,
                    a.captured_at, a.camera_model, a.lens_model,
                    a.focal_length_mm, a.focal_length_35mm, a.f_number, a.shutter_speed_str, a.iso,
                    a.duration_ms, a.fps, f.presence, f.created_at, f.updated_at";
        let effective_limit = filter.limit.filter(|&l| l > 0);
        let mut bind_values: Vec<rusqlite::types::Value> = Vec::new();
        let content_join = if filter.format.is_some() {
            "LEFT JOIN contents c ON c.id = f.content_id"
        } else {
            ""
        };
        let mut sql = if dated_probe {
            let ceiling = filter
                .cursor
                .as_ref()
                .map(|c| &c.captured_at)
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
             WHERE 1 = 1"
                .to_owned()
        } else {
            let scan = if plan == FindPlan::ScanRoles {
                "NOT INDEXED"
            } else {
                ""
            };
            let sc_join = if effective_limit.is_some() {
                ""
            } else {
                "JOIN storage_config sc ON sc.storage_key = f.storage_key"
            };
            format!(
                "SELECT {} FROM files f {scan}
                 {sc_join}
                 LEFT JOIN contents c ON c.id = f.content_id
                 LEFT JOIN assets a ON a.id = f.asset_id
                 WHERE 1 = 1",
                if effective_limit.is_some() {
                    "f.id"
                } else {
                    projection
                },
            )
        };

        match filter
            .presence
            .as_deref()
            .map(|s| s.to_ascii_lowercase())
            .as_deref()
        {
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
                return Err(DbError::InvalidInput(format!(
                    "invalid presence filter '{other}'; expected one of: present, missing, corrupted, all"
                )));
            }
        }

        if let Some(sk) = resolved_storage_key {
            sql.push_str(" AND f.storage_key = ?");
            bind_values.push(sk.into());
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
        crate::repo::append_target_path_and_contains_sql(
            &mut sql, &mut bind_values, "f.rel_path",
            filter.path_prefix.as_deref().map(|p|p.trim_start_matches("./")),
            filter.path_contains.as_deref(),
        );
        if let Some(pat) = &filter.path_regex {
            let trimmed = pat.trim();
            regex::RegexBuilder::new(trimmed)
                .case_insensitive(true)
                .size_limit(2 * 1024 * 1024)
                .build()
                .map_err(|e| DbError::InvalidInput(format!("invalid --path-regex '{trimmed}': {e}")))?;
            sql.push_str(" AND f.rel_path REGEXP ?");
            bind_values.push(trimmed.to_string().into());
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
                      JOIN storage_config sb ON sb.storage_key = fb.storage_key
                      WHERE fb.content_id = f.content_id
                        AND fb.presence = 'present'
                        AND sb.tier = 'backup'
                  )",
            );
        }
        for sk in on_storage_keys {
            let param = bind_values.len() + 1;
            sql.push_str(&format!(
                " AND EXISTS (
                      SELECT 1 FROM files WHERE storage_key = ?{param} AND presence = 'present'
                  )
                  AND f.content_id IS NOT NULL
                  AND EXISTS (
                      SELECT 1 FROM files fon
                      WHERE fon.presence = 'present'
                        AND fon.content_id = f.content_id
                        AND fon.storage_key = ?{param}
                  )"
            ));
            bind_values.push(sk.into());
        }
        for sk in not_on_storage_keys {
            sql.push_str(
                " AND f.content_id IS NOT NULL
                  AND NOT EXISTS (
                      SELECT 1 FROM files fno
                      WHERE fno.presence = 'present'
                        AND fno.content_id = f.content_id
                        AND fno.storage_key = ?
                  )",
            );
            bind_values.push(sk.into());
        }
        if let Some(ts_ns) = added_since_ns {
            sql.push_str(" AND f.created_at >= ?");
            bind_values.push(ts_ns.into());
        }
        if let Some(ts_ns) = updated_since_ns {
            sql.push_str(" AND f.updated_at >= ?");
            bind_values.push(ts_ns.into());
        }
        if let Some(cursor) = &filter.cursor {
            match sort_mode {
                FindSortMode::Added => {
                    let cur_ns = parse_rfc3339_utc_input(&cursor.captured_at)?;
                    sql.push_str(
                        " AND (f.created_at < ? OR (f.created_at = ? AND f.id < ?))",
                    );
                    bind_values.push(cur_ns.into());
                    bind_values.push(cur_ns.into());
                    bind_values.push(cursor.file_id.into());
                }
                FindSortMode::Updated => {
                    let cur_ns = parse_rfc3339_utc_input(&cursor.captured_at)?;
                    sql.push_str(
                        " AND (f.updated_at < ? OR (f.updated_at = ? AND f.id < ?))",
                    );
                    bind_values.push(cur_ns.into());
                    bind_values.push(cur_ns.into());
                    bind_values.push(cursor.file_id.into());
                }
                FindSortMode::Captured => {
                    sql.push_str(
                        " AND (COALESCE(a.captured_at, '') < ? OR (COALESCE(a.captured_at, '') = ? AND f.id > ?))",
                    );
                    bind_values.push(cursor.captured_at.clone().into());
                    bind_values.push(cursor.captured_at.clone().into());
                    bind_values.push(cursor.file_id.into());
                }
            }
        }

        let order_by = match sort_mode {
            FindSortMode::Added => " ORDER BY f.created_at DESC, f.id DESC",
            FindSortMode::Updated => " ORDER BY f.updated_at DESC, f.id DESC",
            FindSortMode::Captured => " ORDER BY COALESCE(a.captured_at, '') DESC, f.id ASC",
        };
        if dated_probe {
            sql.push_str(" ORDER BY a.captured_at DESC, f.id ASC");
        } else {
            sql.push_str(order_by);
        }

        if let Some(limit) = effective_limit {
            sql.push_str(" LIMIT ?");
            bind_values.push(limit.saturating_add(1).into());
            sql = format!(
                "WITH selected AS MATERIALIZED ({sql})
                 SELECT {projection} FROM selected
                 JOIN files f ON f.id = selected.id
                 JOIN storage_config sc ON sc.storage_key = f.storage_key
                 LEFT JOIN contents c ON c.id = f.content_id
                 LEFT JOIN assets a ON a.id = f.asset_id{order_by}"
            );
        }

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(bind_values), |r| {
            Ok((
                FindRow {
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
                },
                r.get::<_, i64>(19)?,
                r.get::<_, i64>(20)?,
            ))
        })?;

        let mut rows_with_ts = Vec::new();
        for row in rows {
            rows_with_ts.push(row?);
        }

        let mut has_more = false;
        if let Some(limit) = effective_limit {
            let cap = limit as usize;
            if rows_with_ts.len() > cap {
                rows_with_ts.truncate(cap);
                has_more = true;
            }
        }

        let next_cursor = if has_more {
            rows_with_ts.last().map(|(last, created_at_ns, updated_at_ns)| {
                let cursor_ts = match sort_mode {
                    FindSortMode::Added => format_utc_ns(*created_at_ns),
                    FindSortMode::Updated => format_utc_ns(*updated_at_ns),
                    FindSortMode::Captured => last.captured_at.clone().unwrap_or_default(),
                };
                FindCursor {
                    captured_at: cursor_ts,
                    file_id: last.file_id,
                }
                .encode()
            })
        } else {
            None
        };

        let items = rows_with_ts.into_iter().map(|(row, _, _)| row).collect();

        Ok(FindPage {
            items,
            has_more,
            next_cursor,
        })
    }

    // -----------------------------------------------------------------------
    // Summary Cache (direct i64 UTC nanoseconds, generation-checked)
    // -----------------------------------------------------------------------

    /// Read a cached summary for `cache_key` ONLY if its stored `generation` matches the
    /// current `catalog_generation`.
    pub fn read_summary_cache<T: DeserializeOwned>(&self, cache_key: &str) -> DbResult<Option<T>> {
        let gen = read_and_validate_catalog_generation(&self.conn)?;
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT payload_json FROM summary_cache WHERE cache_key = ?1 AND generation = ?2",
                params![cache_key, gen],
                |r| r.get(0),
            )
            .optional()?;
        match raw {
            Some(json) => {
                let parsed = serde_json::from_str(&json).map_err(|e| {
                    DbError::InvalidInput(format!(
                        "corrupt summary_cache payload for '{cache_key}': {e}"
                    ))
                })?;
                Ok(Some(parsed))
            }
            None => Ok(None),
        }
    }

    /// Write a cached summary with `computed_at = now_utc_ns()` (SQLite `INTEGER`, no temp triggers),
    /// only if `catalog_generation` still equals `expected_generation`.
    pub fn write_summary_cache<T: Serialize>(
        &self,
        cache_key: &str,
        expected_generation: i64,
        value: &T,
    ) -> DbResult<bool> {
        let payload = serde_json::to_string(value).map_err(|e| {
            DbError::InvalidInput(format!("failed to serialize summary '{cache_key}': {e}"))
        })?;
        let now = now_utc_ns()?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let cur_gen = read_and_validate_catalog_generation(&tx)?;
        if cur_gen != expected_generation {
            tx.rollback()?;
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO summary_cache (cache_key, generation, payload_json, computed_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(cache_key) DO UPDATE SET
                 generation = excluded.generation,
                 payload_json = excluded.payload_json,
                 computed_at = excluded.computed_at",
            params![cache_key, expected_generation, payload, now],
        )?;
        tx.commit()?;
        Ok(true)
    }

    // -----------------------------------------------------------------------
    // Standard 3 Summaries (`status`, `coverage`, `stats:default`)
    // -----------------------------------------------------------------------

    /// Compute and cache all 3 standard summaries (`status`, `coverage`, `stats:default`) in one
    /// single-pass scan over `files` and `contents`, writing `summary_cache.computed_at` directly
    /// as `i64` UTC nanoseconds.
    ///
    /// Intentional v11 observation difference from v10:
    /// - Storage `root_path`, `status`, and `last_seen_at` are host-scoped via `storage_mounts`
    ///   and `mount_probe` (`retired = 1` -> `"retired"`, no probe -> `"unobserved"`).
    /// - Never falls back to `legacy_location.root_path`.
    pub fn refresh_standard_summaries(
        &self,
        host_id: Option<&str>,
    ) -> DbResult<(StatusReport, StorageCoverageReport, StatsReport)> {
        let (gen, reports) = {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
            let gen = read_and_validate_catalog_generation(&tx)?;
            let reports = match self.combined_summaries_in_tx(&tx, host_id)? {
                Some(r) => r,
                None => (
                    self.status_uncached_in_tx(&tx, host_id)?,
                    self.storage_coverage_matrix_uncached_in_tx(&tx)?,
                    self.stats_filtered_uncached_in_tx(&tx, &StatsFilter::default(), host_id)?,
                ),
            };
            (gen, reports)
        };

        let _ = self.write_summary_cache("status", gen, &reports.0)?;
        let _ = self.write_summary_cache("coverage", gen, &reports.1)?;
        let _ = self.write_summary_cache("stats:default", gen, &reports.2)?;
        Ok(reports)
    }

    pub fn status(&self, host_id: Option<&str>) -> DbResult<StatusReport> {
        if let Some(mut cached) = self.read_summary_cache::<StatusReport>("status")? {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
            let live = self.load_storage_stats_in_tx(&tx, host_id, false)?;
            overlay_host_observations(&mut cached.storages, &live);
            return Ok(cached);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        self.status_uncached_in_tx(&tx, host_id)
    }

    pub fn storage_coverage_matrix(&self) -> DbResult<StorageCoverageReport> {
        if let Some(cached) = self.read_summary_cache::<StorageCoverageReport>("coverage")? {
            return Ok(cached);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        self.storage_coverage_matrix_uncached_in_tx(&tx)
    }

    pub fn stats(&self, host_id: Option<&str>) -> DbResult<StatsReport> {
        if let Some(mut cached) = self.read_summary_cache::<StatsReport>("stats:default")? {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
            let live = self.load_storage_stats_in_tx(&tx, host_id, false)?;
            overlay_host_observations(&mut cached.by_storage, &live);
            cached.by_camera.truncate(30);
            cached.by_lens.truncate(30);
            return Ok(cached);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        self.stats_filtered_uncached_in_tx(&tx, &StatsFilter::default(), host_id)
    }

    pub fn stats_filtered(
        &self,
        filter: &StatsFilter,
        host_id: Option<&str>,
    ) -> DbResult<StatsReport> {
        if filter.is_default() {
            return self.stats(host_id);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        self.stats_filtered_uncached_in_tx(&tx, filter, host_id)
    }

    /// Cached reports can be shared by hosts, but mount observations cannot.
    pub fn refresh_storage_observations(
        &self,
        rows: &mut [StorageStatsRow],
        host_id: &str,
    ) -> DbResult<()> {
        let tx = self.conn.unchecked_transaction()?;
        let live = self.load_storage_stats_in_tx(&tx, Some(host_id), false)?;
        overlay_host_observations(rows, &live);
        Ok(())
    }

    fn load_storage_stats_in_tx(
        &self,
        tx: &Transaction<'_>,
        host_id: Option<&str>,
        with_counts: bool,
    ) -> DbResult<Vec<(i64, StorageStatsRow)>> {
        let mut stmt = if with_counts {
            tx.prepare(
                "SELECT sc.storage_key, sc.id,
                        COALESCE(sm.root_path, ''),
                        sc.media_type, sc.tier, sc.priority, sc.access_mode, sc.backup_mode,
                        CASE
                            WHEN sc.retired = 1 THEN 'retired'
                            WHEN mp.state IS NOT NULL THEN mp.state
                            ELSE 'unobserved'
                        END AS status,
                        sc.failure_domain,
                        COALESCE(SUM(CASE WHEN f.presence = 'present' THEN 1 ELSE 0 END), 0) AS present_files,
                        COALESCE(SUM(CASE WHEN f.presence = 'missing' THEN 1 ELSE 0 END), 0) AS missing_files,
                        COALESCE(SUM(CASE WHEN f.presence = 'present' THEN f.byte_size ELSE 0 END), 0) AS total_bytes,
                        mp.checked_at
                 FROM storage_config sc
                 LEFT JOIN storage_mounts sm ON sm.storage_key = sc.storage_key AND sm.host_id = ?1
                 LEFT JOIN mount_probe mp ON mp.storage_key = sc.storage_key AND mp.host_id = ?1
                 LEFT JOIN files f ON f.storage_key = sc.storage_key
                 GROUP BY sc.storage_key
                 ORDER BY sc.id ASC",
            )?
        } else {
            tx.prepare(
                "SELECT sc.storage_key, sc.id,
                        COALESCE(sm.root_path, ''),
                        sc.media_type, sc.tier, sc.priority, sc.access_mode, sc.backup_mode,
                        CASE
                            WHEN sc.retired = 1 THEN 'retired'
                            WHEN mp.state IS NOT NULL THEN mp.state
                            ELSE 'unobserved'
                        END AS status,
                        sc.failure_domain,
                        0, 0, 0,
                        mp.checked_at
                 FROM storage_config sc
                 LEFT JOIN storage_mounts sm ON sm.storage_key = sc.storage_key AND sm.host_id = ?1
                 LEFT JOIN mount_probe mp ON mp.storage_key = sc.storage_key AND mp.host_id = ?1
                 ORDER BY sc.id ASC",
            )?
        };

        let rows = stmt
            .query_map(params![host_id], |r| {
                let checked_at: Option<i64> = r.get(13)?;
                Ok((
                    r.get::<_, i64>(0)?,
                    StorageStatsRow {
                        storage_id: r.get(1)?,
                        root_path: r.get(2)?,
                        media_type: r.get(3)?,
                        tier: r.get(4)?,
                        priority: r.get(5)?,
                        access_mode: r.get(6)?,
                        backup_mode: r.get(7)?,
                        status: r.get(8)?,
                        failure_domain: r.get(9)?,
                        present_files: r.get(10)?,
                        missing_files: r.get(11)?,
                        total_bytes: r.get(12)?,
                        last_seen_at: checked_at.map(format_utc_ns),
                    },
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    fn load_coverage_storages_in_tx(
        &self,
        tx: &Transaction<'_>,
    ) -> DbResult<Vec<(i64, StorageCoverageStorage)>> {
        let mut stmt = tx.prepare(
            "SELECT s.storage_key, s.id, s.tier, s.media_type, s.priority,
                    COALESCE(NULLIF(TRIM(s.backup_domain), ''), NULLIF(TRIM(s.failure_domain), ''), s.id)
             FROM storage_config s
             WHERE s.tier != 'quarantine'
             ORDER BY CASE WHEN s.tier = 'backup' THEN 0 ELSE 1 END ASC,
                      s.priority DESC,
                      s.id ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                let tier: String = r.get(2)?;
                Ok((
                    r.get::<_, i64>(0)?,
                    StorageCoverageStorage {
                        storage_id: r.get(1)?,
                        is_backup: tier == "backup",
                        tier,
                        media_type: r.get(3)?,
                        priority: r.get(4)?,
                        failure_domain: r.get(5)?,
                        present_contents: 0,
                        total_bytes: 0,
                    },
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    fn combined_summaries_in_tx(
        &self,
        tx: &Transaction<'_>,
        host_id: Option<&str>,
    ) -> DbResult<Option<(StatusReport, StorageCoverageReport, StatsReport)>> {
        let cov_rows = self.load_coverage_storages_in_tx(tx)?;
        let total_contents: i64 =
            tx.query_row("SELECT count(*) FROM contents", [], |r| r.get(0))?;
        if cov_rows.len() > u64::BITS as usize || total_contents > 1_000_000 {
            return Ok(None);
        }
        let mut copies = HashMap::<i64, Copies>::new();
        if copies.try_reserve(total_contents as usize).is_err() {
            return Ok(None);
        }

        let mut locations: Vec<StorageCoverageStorage> =
            cov_rows.iter().map(|(_, s)| s.clone()).collect();
        let cov_key_to_idx: HashMap<i64, usize> = cov_rows
            .iter()
            .enumerate()
            .map(|(i, (sk, _))| (*sk, i))
            .collect();

        let st_rows = self.load_storage_stats_in_tx(tx, host_id, false)?;
        let mut status = StatusReport {
            schema_version: tx.query_row(
                "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
                [],
                |r| r.get(0),
            )?,
            total_assets: tx.query_row("SELECT count(*) FROM assets", [], |r| r.get(0))?,
            total_contents,
            total_present_files: 0,
            total_missing_files: 0,
            total_present_bytes: 0,
            storages: st_rows.iter().map(|(_, s)| s.clone()).collect(),
        };

        let mut domains: Vec<BucketCount> = Vec::new();
        let mut key_lookup: HashMap<i64, (usize, u64, u64)> = HashMap::new();
        for (index, (sk, _)) in st_rows.iter().enumerate() {
            let mut location_bit = 0u64;
            let mut domain_bit = 0u64;
            if let Some(&i) = cov_key_to_idx.get(sk) {
                location_bit = 1u64 << i;
                if locations[i].is_backup {
                    let label = &locations[i].failure_domain;
                    let d = domains
                        .iter()
                        .position(|b| &b.label == label)
                        .unwrap_or_else(|| {
                            domains.push(BucketCount {
                                label: label.clone(),
                                count: 0,
                                total_bytes: 0,
                            });
                            domains.len() - 1
                        });
                    domain_bit = 1u64 << d;
                }
            }
            key_lookup.insert(*sk, (index, location_bit, domain_bit));
        }

        let mut formats = HashMap::<String, (i64, i64)>::new();
        {
            let mut stmt = tx.prepare(
                "SELECT storage_key, presence = 'present', byte_size, content_id, role != 'quarantined'
                 FROM files NOT INDEXED WHERE presence IN ('present','missing')",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let sk: i64 = row.get(0)?;
                let Some(&(index, location, domain)) = key_lookup.get(&sk) else {
                    return Ok(None);
                };
                let st = &mut status.storages[index];
                if !row.get::<_, bool>(1)? {
                    st.missing_files += 1;
                    status.total_missing_files += 1;
                    continue;
                }
                let size: i64 = row.get(2)?;
                if size < 0 || status.total_present_bytes.checked_add(size).is_none() {
                    return Ok(None);
                }
                st.present_files += 1;
                st.total_bytes += size;
                status.total_present_files += 1;
                status.total_present_bytes += size;
                if let Some(id) = row.get::<_, Option<i64>>(3)? {
                    let entry = copies.entry(id).or_default();
                    entry.files += 1;
                    entry.bytes += size;
                    entry.domains |= domain;
                    if row.get::<_, bool>(4)? {
                        entry.locations |= location;
                    }
                } else {
                    let unknown = formats.entry("unknown".into()).or_default();
                    unknown.0 += 1;
                    unknown.1 += size;
                }
            }
        }

        let present = copies.len() as i64;
        let mut backed_up = 0i64;
        let mut multiple = 0i64;
        let mut combinations = HashMap::<u64, (u64, u64)>::new();
        {
            let mut stmt = tx.prepare(
                "SELECT id, byte_size, COALESCE(format, 'unknown') FROM contents NOT INDEXED",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let Some(entry) = copies.remove(&row.get::<_, i64>(0)?) else {
                    continue;
                };
                let size: i64 = row.get(1)?;
                let fmt = formats.entry(row.get(2)?).or_default();
                fmt.0 += entry.files;
                fmt.1 += entry.bytes;
                backed_up += i64::from(entry.domains != 0);
                multiple += i64::from(entry.domains.count_ones() >= 2);
                for d in bits(entry.domains) {
                    domains[d].count += 1;
                    let Some(bytes) = domains[d].total_bytes.checked_add(size) else {
                        return Ok(None);
                    };
                    domains[d].total_bytes = bytes;
                }
                if entry.locations != 0 {
                    let group = combinations.entry(entry.locations).or_default();
                    group.0 += 1;
                    group.1 += size.max(0) as u64;
                }
            }
        }
        if !copies.is_empty() {
            return Ok(None);
        }
        drop(copies);

        let mut groups = HashMap::new();
        for (mask, (count, bytes)) in combinations {
            let indices: Vec<_> = bits(mask).collect();
            for &i in &indices {
                locations[i].present_contents += count;
                locations[i].total_bytes += bytes;
            }
            groups.insert(indices, (count, bytes));
        }
        domains.retain(|b| b.count > 0);
        domains.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.label.cmp(&b.label)));
        let mut by_format: Vec<_> = formats
            .into_iter()
            .map(|(label, (count, total_bytes))| BucketCount {
                label,
                count,
                total_bytes,
            })
            .collect();
        by_format.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| b.label.cmp(&a.label)));
        let (by_camera, by_lens) = self.gear_buckets_in_tx(tx, &StatsFilter::default())?;
        let stats = StatsReport {
            total_assets: status.total_assets,
            total_contents: present,
            total_present_files: status.total_present_files,
            total_present_bytes: status.total_present_bytes,
            backed_up_contents: backed_up,
            backed_up_2plus_domains: multiple,
            by_backup_domain: domains,
            by_format,
            by_camera,
            by_lens,
            by_storage: status.storages.clone(),
        };
        Ok(Some((
            status,
            finish_coverage(locations, groups),
            stats,
        )))
    }

    pub(crate) fn status_uncached_in_tx(
        &self,
        tx: &Transaction<'_>,
        host_id: Option<&str>,
    ) -> DbResult<StatusReport> {
        let schema_version: i64 = tx.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |r| r.get(0),
        )?;
        let total_assets: i64 = tx.query_row("SELECT COUNT(*) FROM assets", [], |r| r.get(0))?;
        let total_contents: i64 =
            tx.query_row("SELECT COUNT(*) FROM contents", [], |r| r.get(0))?;
        let total_present_files: i64 = tx.query_row(
            "SELECT COUNT(*) FROM files WHERE presence = 'present'",
            [],
            |r| r.get(0),
        )?;
        let total_missing_files: i64 = tx.query_row(
            "SELECT COUNT(*) FROM files WHERE presence = 'missing'",
            [],
            |r| r.get(0),
        )?;
        let total_present_bytes: i64 = tx.query_row(
            "SELECT COALESCE(SUM(byte_size), 0) FROM files WHERE presence = 'present'",
            [],
            |r| r.get(0),
        )?;
        let storages = self
            .load_storage_stats_in_tx(tx, host_id, true)?
            .into_iter()
            .map(|(_, s)| s)
            .collect();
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

    pub(crate) fn storage_coverage_matrix_uncached_in_tx(
        &self,
        tx: &Transaction<'_>,
    ) -> DbResult<StorageCoverageReport> {
        let cov_rows = self.load_coverage_storages_in_tx(tx)?;
        let mut storages: Vec<StorageCoverageStorage> =
            cov_rows.iter().map(|(_, s)| s.clone()).collect();
        let sk_to_idx: HashMap<i64, usize> = cov_rows
            .iter()
            .enumerate()
            .map(|(i, (sk, _))| (*sk, i))
            .collect();

        let mut stmt = tx.prepare(
            "SELECT f.content_id, c.byte_size, f.storage_key
             FROM files f
             JOIN contents c ON c.id = f.content_id
             JOIN storage_config s ON s.storage_key = f.storage_key
             WHERE f.presence = 'present'
               AND f.content_id IS NOT NULL
               AND f.role != 'quarantined'
               AND s.tier != 'quarantine'
             ORDER BY f.content_id ASC",
        )?;

        let mut combo_map: HashMap<Vec<usize>, (u64, u64)> = HashMap::new();
        let mut cur_cid: Option<i64> = None;
        let mut cur_bytes: u64 = 0;
        let mut cur_idxs: Vec<usize> = Vec::new();

        let flush = |idxs: &mut Vec<usize>,
                     bytes: u64,
                     storages: &mut [StorageCoverageStorage],
                     combo_map: &mut HashMap<Vec<usize>, (u64, u64)>| {
            if idxs.is_empty() {
                return;
            }
            idxs.sort_unstable();
            idxs.dedup();
            for &i in idxs.iter() {
                storages[i].present_contents += 1;
                storages[i].total_bytes += bytes;
            }
            let entry = combo_map.entry(idxs.clone()).or_insert((0, 0));
            entry.0 += 1;
            entry.1 += bytes;
            idxs.clear();
        };

        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let cid: i64 = r.get(0)?;
            let bytes = r.get::<_, i64>(1)?.max(0) as u64;
            let sk: i64 = r.get(2)?;
            if cur_cid != Some(cid) {
                flush(&mut cur_idxs, cur_bytes, &mut storages, &mut combo_map);
                cur_cid = Some(cid);
                cur_bytes = bytes;
            }
            if let Some(&idx) = sk_to_idx.get(&sk) {
                cur_idxs.push(idx);
            }
        }
        flush(&mut cur_idxs, cur_bytes, &mut storages, &mut combo_map);

        Ok(finish_coverage(storages, combo_map))
    }

    fn gear_buckets_in_tx(
        &self,
        tx: &Transaction<'_>,
        filter: &StatsFilter,
    ) -> DbResult<(Vec<BucketCount>, Vec<BucketCount>)> {
        let (where_sql, binds) = build_asset_where(filter);
        let cam_sql = format!(
            "SELECT COALESCE(NULLIF(TRIM(a.camera_model), ''), '(unknown)') AS label, COUNT(*) AS cnt
             FROM assets a {where_sql}
             GROUP BY label
             ORDER BY cnt DESC, label DESC LIMIT 30"
        );
        let mut cam_stmt = tx.prepare(&cam_sql)?;
        let by_camera = cam_stmt
            .query_map(rusqlite::params_from_iter(binds.clone()), |r| {
                Ok(BucketCount {
                    label: r.get(0)?,
                    count: r.get(1)?,
                    total_bytes: 0,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let lens_sql = format!(
            "SELECT COALESCE(NULLIF(TRIM(a.lens_model), ''), '(unknown)') AS label, COUNT(*) AS cnt
             FROM assets a {where_sql}
             GROUP BY label
             ORDER BY cnt DESC, label DESC"
        );
        let mut lens_stmt = tx.prepare(&lens_sql)?;
        let raw_lenses: Vec<(String, i64)> = lens_stmt
            .query_map(rusqlite::params_from_iter(binds), |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let by_lens = if filter.split_extenders {
            let mut merged: HashMap<String, i64> = HashMap::new();
            for (label, cnt) in raw_lenses {
                if label == "(unknown)" {
                    *merged.entry(label).or_insert(0) += cnt;
                } else {
                    let (parent, ext) = split_lens_extender(&label);
                    *merged.entry(parent).or_insert(0) += cnt;
                    if let Some(ext_name) = ext {
                        *merged.entry(ext_name).or_insert(0) += cnt;
                    }
                }
            }
            let mut v: Vec<BucketCount> = merged
                .into_iter()
                .map(|(label, count)| BucketCount {
                    label,
                    count,
                    total_bytes: 0,
                })
                .collect();
            v.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.label.cmp(&b.label)));
            v.truncate(30);
            v
        } else {
            raw_lenses
                .into_iter()
                .take(30)
                .map(|(label, count)| BucketCount {
                    label,
                    count,
                    total_bytes: 0,
                })
                .collect()
        };

        Ok((by_camera, by_lens))
    }

    pub(crate) fn stats_filtered_uncached_in_tx(
        &self,
        tx: &Transaction<'_>,
        filter: &StatsFilter,
        host_id: Option<&str>,
    ) -> DbResult<StatsReport> {
        let (where_sql, binds) = build_asset_where(filter);
        let total_assets: i64 = tx.query_row(
            &format!("SELECT COUNT(*) FROM assets a {where_sql}"),
            rusqlite::params_from_iter(binds.clone()),
            |r| r.get(0),
        )?;
        let (total_contents, total_present_files, total_present_bytes): (i64, i64, i64) = if filter
            .has_asset_filter()
        {
            tx.query_row(
                &format!(
                    "SELECT COUNT(DISTINCT f.content_id), COUNT(*), COALESCE(SUM(f.byte_size), 0)
                     FROM files f
                     JOIN assets a ON a.id = f.asset_id
                     {where_sql} AND f.presence = 'present'"
                ),
                rusqlite::params_from_iter(binds.clone()),
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?
        } else {
            tx.query_row(
                "SELECT COUNT(DISTINCT content_id), COUNT(*), COALESCE(SUM(byte_size), 0)
                 FROM files WHERE presence = 'present'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?
        };

        let (backed_up_contents, backed_up_2plus_domains): (i64, i64) = tx.query_row(
            "SELECT
                COUNT(*),
                COALESCE(SUM(CASE WHEN dom_cnt >= 2 THEN 1 ELSE 0 END), 0)
             FROM (
                SELECT f.content_id,
                       COUNT(DISTINCT COALESCE(NULLIF(TRIM(s.backup_domain), ''), NULLIF(TRIM(s.failure_domain), ''), s.id)) AS dom_cnt
                FROM files f
                JOIN storage_config s ON s.storage_key = f.storage_key
                WHERE f.presence = 'present' AND f.content_id IS NOT NULL AND s.tier = 'backup'
                GROUP BY f.content_id
             )",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;

        let mut dom_stmt = tx.prepare(
            "SELECT dom, COUNT(*), COALESCE(SUM(byte_size), 0)
             FROM (
                SELECT DISTINCT
                    COALESCE(NULLIF(TRIM(s.backup_domain), ''), NULLIF(TRIM(s.failure_domain), ''), s.id) AS dom,
                    f.content_id,
                    c.byte_size
                FROM files f
                JOIN storage_config s ON s.storage_key = f.storage_key
                JOIN contents c ON c.id = f.content_id
                WHERE f.presence = 'present' AND f.content_id IS NOT NULL AND s.tier = 'backup'
             )
             GROUP BY dom
             ORDER BY COUNT(*) DESC, dom ASC",
        )?;
        let by_backup_domain = dom_stmt
            .query_map([], |r| {
                Ok(BucketCount {
                    label: r.get(0)?,
                    count: r.get(1)?,
                    total_bytes: r.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let mut fmt_stmt = tx.prepare(
            "SELECT COALESCE(c.format, 'unknown') AS fmt, COUNT(*), COALESCE(SUM(f.byte_size), 0)
             FROM files f
             LEFT JOIN contents c ON c.id = f.content_id
             WHERE f.presence = 'present'
             GROUP BY fmt
             ORDER BY COUNT(*) DESC, fmt DESC",
        )?;
        let by_format = fmt_stmt
            .query_map([], |r| {
                Ok(BucketCount {
                    label: r.get(0)?,
                    count: r.get(1)?,
                    total_bytes: r.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let (by_camera, by_lens) = self.gear_buckets_in_tx(tx, filter)?;
        let by_storage = self
            .load_storage_stats_in_tx(tx, host_id, true)?
            .into_iter()
            .map(|(_, s)| s)
            .collect();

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
            by_storage,
        })
    }

    // -----------------------------------------------------------------------
    // Asset Curation Updates (direct i64 UTC nanoseconds, no temp triggers)
    // -----------------------------------------------------------------------

    /// Batch-update `assets.hot_pinned` for `asset_ids` in a single transaction, writing
    /// `updated_at = now_utc_ns()` directly as SQLite `INTEGER` (no temp triggers) and
    /// bumping `catalog_generation` when any row is updated.
    pub fn set_asset_hot_pinned(&self, asset_ids: &[i64], pinned: bool) -> DbResult<usize> {
        if asset_ids.is_empty() {
            return Ok(0);
        }
        let now = now_utc_ns()?;
        let flag = i64::from(pinned);
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let mut updated = 0usize;
        {
            let mut stmt = tx.prepare_cached(
                "UPDATE assets SET hot_pinned = ?1, updated_at = ?2 WHERE id = ?3",
            )?;
            for &aid in asset_ids {
                updated += stmt.execute(params![flag, now, aid])?;
            }
        }
        if updated > 0 {
            bump_v11_catalog_generation(&tx)?;
        }
        tx.commit()?;
        Ok(updated)
    }

    /// Update `assets.rating` (`0..=5`) for a live Asset with `updated_at = now_utc_ns()`
    /// and bump `catalog_generation`.
    pub fn set_asset_rating(&self, asset_id: i64, rating: i64) -> DbResult<()> {
        if !(0..=5).contains(&rating) {
            return Err(DbError::InvalidInput(format!(
                "invalid rating {rating}: expected 0..=5"
            )));
        }
        let now = now_utc_ns()?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let n = tx.execute(
            "UPDATE assets SET rating = ?1, updated_at = ?2 WHERE id = ?3",
            params![rating, now, asset_id],
        )?;
        if n == 0 {
            return Err(DbError::InvalidInput(format!(
                "unknown live asset #{asset_id}"
            )));
        }
        bump_v11_catalog_generation(&tx)?;
        tx.commit()?;
        Ok(())
    }

    /// Update `assets.pick_status` (`unreviewed` / `picked` / `rejected`) for a live Asset
    /// with `updated_at = now_utc_ns()` and bump `catalog_generation`.
    pub fn set_asset_pick_status(&self, asset_id: i64, pick_status: &str) -> DbResult<()> {
        if !matches!(pick_status, "unreviewed" | "picked" | "rejected") {
            return Err(DbError::InvalidInput(format!(
                "invalid pick_status '{pick_status}': expected unreviewed, picked, or rejected"
            )));
        }
        let now = now_utc_ns()?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let n = tx.execute(
            "UPDATE assets SET pick_status = ?1, updated_at = ?2 WHERE id = ?3",
            params![pick_status, now, asset_id],
        )?;
        if n == 0 {
            return Err(DbError::InvalidInput(format!(
                "unknown live asset #{asset_id}"
            )));
        }
        bump_v11_catalog_generation(&tx)?;
        tx.commit()?;
        Ok(())
    }

    /// Update `assets.is_favorite` for a live Asset with `updated_at = now_utc_ns()`
    /// and bump `catalog_generation`.
    pub fn set_asset_favorite(&self, asset_id: i64, is_favorite: bool) -> DbResult<()> {
        let now = now_utc_ns()?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let n = tx.execute(
            "UPDATE assets SET is_favorite = ?1, updated_at = ?2 WHERE id = ?3",
            params![i64::from(is_favorite), now, asset_id],
        )?;
        if n == 0 {
            return Err(DbError::InvalidInput(format!(
                "unknown live asset #{asset_id}"
            )));
        }
        bump_v11_catalog_generation(&tx)?;
        tx.commit()?;
        Ok(())
    }
}

fn build_asset_where(filter: &StatsFilter) -> (String, Vec<rusqlite::types::Value>) {
    let mut clauses = Vec::new();
    let mut binds: Vec<rusqlite::types::Value> = Vec::new();
    if let Some(y) = filter.year.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        clauses.push("substr(a.captured_at, 1, 4) = ?".to_string());
        binds.push(y.to_string().into());
    }
    if let Some(cam) = filter
        .camera
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        clauses.push("LOWER(COALESCE(a.camera_model, '')) LIKE LOWER(?)".to_string());
        binds.push(format!("%{cam}%").into());
    }
    if let Some(lens) = filter
        .lens
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        clauses.push("LOWER(COALESCE(a.lens_model, '')) LIKE LOWER(?)".to_string());
        binds.push(format!("%{lens}%").into());
    }
    if clauses.is_empty() {
        ("WHERE 1 = 1".to_string(), binds)
    } else {
        (format!("WHERE {}", clauses.join(" AND ")), binds)
    }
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

    let mut raw_segments: Vec<(usize, StorageCoverageSegment)> = Vec::with_capacity(combo_map.len());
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

    raw_segments.sort_by(|(idx_a, a), (idx_b, b)| {
        a.has_backup
            .cmp(&b.has_backup)
            .reverse()
            .then_with(|| b.backup_domains.cmp(&a.backup_domains))
            .then_with(|| idx_a.cmp(idx_b))
            .then_with(|| b.total_bytes.cmp(&a.total_bytes))
            .then_with(|| a.storage_ids.cmp(&b.storage_ids))
    });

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
        segments: raw_segments.into_iter().map(|(_, s)| s).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v11::assets::CreateAssetInput;
    use crate::v11::metadata::{MetadataField, MetadataValue};
    use wing_photovault_core::model::ExtractedMetadata;

    fn seed_storage(
        db: &V11Database,
        id: &str,
        tier: &str,
        priority: i32,
        failure_domain: Option<&str>,
    ) -> i64 {
        db.conn()
            .execute(
                "INSERT INTO storage_config (
                    id, media_type, tier, created_at, updated_at, priority, failure_domain, retired
                 ) VALUES (?1, 'ssd', ?2, 1000, 1000, ?3, ?4, 0)",
                params![id, tier, priority, failure_domain],
            )
            .unwrap();
        db.conn().last_insert_rowid()
    }

    #[test]
    fn status_and_stats_keep_v10_id_order_even_with_an_old_cache() {
        let db = V11Database::create_in_memory().unwrap();
        seed_storage(&db, "z", "hot", 100, None);
        seed_storage(&db, "a", "warm", 1, None);
        let mut status = db.status(None).unwrap();
        let mut stats = db.stats(None).unwrap();
        assert_eq!(status.storages[0].storage_id, "a");
        assert_eq!(stats.by_storage[0].storage_id, "a");
        status.storages.reverse();
        stats.by_storage.reverse();
        let gen = db.catalog_generation().unwrap();
        assert!(db.write_summary_cache("status", gen, &status).unwrap());
        assert!(db.write_summary_cache("stats:default", gen, &stats).unwrap());
        assert_eq!(db.status(None).unwrap().storages[0].storage_id, "a");
        assert_eq!(db.stats(None).unwrap().by_storage[0].storage_id, "a");
    }

    #[test]
    fn equipment_reports_keep_top_thirty_after_grouping() {
        let db = V11Database::create_in_memory().unwrap();
        db.conn().execute_batch(
            "WITH RECURSIVE series(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM series WHERE n<35)
             INSERT INTO assets(public_id,camera_model,lens_model,created_at,updated_at)
             SELECT printf('id%02d',n),printf('camera%02d',n),printf('lens%02d',n),1,1 FROM series"
        ).unwrap();
        for split_extenders in [false, true] {
            let filter = StatsFilter { split_extenders, ..Default::default() };
            let stats = db.stats_filtered(&filter, None).unwrap();
            assert_eq!(stats.by_camera.len(), 30);
            assert_eq!(stats.by_lens.len(), 30);
            assert_eq!(stats.by_camera[0].label, "camera35");
            assert_eq!(stats.by_lens[0].label, if split_extenders { "lens01" } else { "lens35" });
        }
    }

    fn seed_content_and_file(
        db: &V11Database,
        sk: i64,
        hash_hex: &str,
        rel_path: &str,
        asset_id: i64,
        format: &str,
        byte_size: i64,
    ) -> (i64, i64) {
        db.conn()
            .execute(
                "INSERT INTO contents (hash_algo, hash_hex, byte_size, media_kind, format, created_at)
                 VALUES ('blake3', ?1, ?2, 'image', ?3, 1000)",
                params![hash_hex, byte_size, format],
            )
            .unwrap();
        let cid = db.conn().last_insert_rowid();
        db.assign_content_to_asset(cid, asset_id).unwrap();
        db.conn()
            .execute(
                "INSERT INTO files (
                    storage_key, rel_path, file_name, file_stem, ext, byte_size, mtime_ns,
                    content_id, asset_id, role, presence, created_at, updated_at
                 ) VALUES (?1, ?2, 'img.jpg', 'img', '.jpg', ?3, 1000, ?4, ?5, 'original', 'present', 1000, 1000)",
                params![sk, rel_path, byte_size, cid, asset_id],
            )
            .unwrap();
        (cid, db.conn().last_insert_rowid())
    }

    #[test]
    fn b10_5_six_find_conditions_keyset_cursors_standard_3_summaries_and_100_pin_updates() {
        let db = V11Database::create_in_memory().unwrap();
        let sk_hot = seed_storage(&db, "hot_1", "hot", 100, Some("local-pc"));
        let sk_bak1 = seed_storage(&db, "bak_1", "backup", 10, Some("nas-a"));
        let sk_bak2 = seed_storage(&db, "bak_2", "backup", 5, Some("usb-b"));

        // Seed 120 Assets with varied dates, cameras/lenses, ISO, and backups.
        let mut asset_ids = Vec::with_capacity(120);
        for i in 0..120i64 {
            let day = 1 + (i % 28);
            let hour = (i / 28) % 24;
            let captured = format!("2026-06-{day:02}T{hour:02}:{:02}:00", i % 60);
            let cam = if i % 2 == 0 {
                "Canon EOS R5"
            } else {
                "Nikon Z8"
            };
            let lens = if i % 2 == 0 {
                "RF24-70mm F2.8 L"
            } else {
                "NIKKOR Z 24-70mm"
            };
            let iso = if i % 3 == 0 { 1600 } else { 200 };
            let a = db.create_asset(&CreateAssetInput::default()).unwrap();
            asset_ids.push(a.id);

            let (cid, _) = seed_content_and_file(
                &db,
                sk_hot,
                &format!("h{i:06}"),
                &format!("2026/{i:04}.jpg"),
                a.id,
                "jpg",
                1000 + i,
            );
            db.upsert_content_metadata(
                cid,
                &ExtractedMetadata {
                    extractor: "native".into(),
                    captured_at: Some(captured),
                    camera_model: Some(cam.into()),
                    lens_model: Some(lens.into()),
                    iso: Some(iso),
                    ..Default::default()
                },
            )
            .unwrap();
            // Back up even items to bak_1, and multiples of 4 also to bak_2 (2+ domains).
            if i % 2 == 0 {
                db.conn()
                    .execute(
                        "INSERT INTO files (
                            storage_key, rel_path, file_name, file_stem, ext, byte_size, mtime_ns,
                            content_id, asset_id, role, presence, created_at, updated_at
                         ) VALUES (?1, ?2, 'img.jpg', 'img', '.jpg', ?3, 1000, ?4, ?5, 'backup', 'present', 1000, 1000)",
                        params![sk_bak1, format!("2026/{i:04}.jpg"), 1000 + i, cid, a.id],
                    )
                    .unwrap();
            }
            if i % 4 == 0 {
                db.conn()
                    .execute(
                        "INSERT INTO files (
                            storage_key, rel_path, file_name, file_stem, ext, byte_size, mtime_ns,
                            content_id, asset_id, role, presence, created_at, updated_at
                         ) VALUES (?1, ?2, 'img.jpg', 'img', '.jpg', ?3, 1000, ?4, ?5, 'backup', 'present', 1000, 1000)",
                        params![sk_bak2, format!("2026/{i:04}.jpg"), 1000 + i, cid, a.id],
                    )
                    .unwrap();
            }
        }

        // B10-5 Condition 1 & 2: first page (limit 50) + next cursor page — no overlap, exact order.
        let p1 = db
            .find_page(&FindFilter {
                limit: Some(50),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(p1.items.len(), 50);
        assert!(p1.has_more);
        assert!(p1.items.iter().all(|r| r.storage_id == "hot_1" || r.storage_id == "bak_1" || r.storage_id == "bak_2"));
        let next_cur = FindCursor::decode(p1.next_cursor.as_deref().unwrap()).unwrap();
        let p2 = db
            .find_page(&FindFilter {
                limit: Some(50),
                cursor: Some(next_cur),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(p2.items.len(), 50);
        assert!(p2.has_more);
        // Verify strict ordering across page boundary.
        let last_p1 = p1.items.last().unwrap();
        let first_p2 = p2.items.first().unwrap();
        assert!(
            (last_p1.captured_at.as_deref().unwrap_or("") > first_p2.captured_at.as_deref().unwrap_or(""))
                || (last_p1.captured_at == first_p2.captured_at && last_p1.file_id < first_p2.file_id)
        );

        // B10-5 Condition 3: camera + lens filter.
        let gear_page = db
            .find_page(&FindFilter {
                camera: Some("Canon EOS R5".into()),
                lens: Some("RF24-70mm".into()),
                limit: Some(50),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(gear_page.items.len(), 50);
        assert!(gear_page
            .items
            .iter()
            .all(|r| r.camera_model.as_deref() == Some("Canon EOS R5")));

        // B10-5 Condition 4: deep cursor jump.
        let deep_page = db
            .find_page(&FindFilter {
                cursor: Some(FindCursor {
                    captured_at: "2026-06-10T00:00:00".into(),
                    file_id: 0,
                }),
                limit: Some(50),
                ..Default::default()
            })
            .unwrap();
        assert!(!deep_page.items.is_empty());
        assert!(deep_page
            .items
            .iter()
            .all(|r| r.captured_at.as_deref().unwrap_or("") <= "2026-06-10T00:00:00"));

        // B10-5 Condition 5: min_iso >= 800.
        let iso_page = db
            .find_page(&FindFilter {
                min_iso: Some(800),
                limit: Some(50),
                ..Default::default()
            })
            .unwrap();
        assert!(!iso_page.items.is_empty());
        assert!(iso_page.items.iter().all(|r| r.iso.unwrap_or(0) >= 800));

        // B10-5 Condition 6: storage_id resolved via storage_config.id -> storage_key.
        let st_page = db
            .find_page(&FindFilter {
                storage_id: Some("bak_2".into()),
                limit: Some(50),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(st_page.items.len(), 30);
        assert!(st_page.items.iter().all(|r| r.storage_id == "bak_2"));

        // Standard 3 summaries + cache verification (NO temp triggers; computed_at MUST be SQLite INTEGER).
        let (st_rep, cov_rep, stats_rep) = db.refresh_standard_summaries(None).unwrap();
        assert_eq!(st_rep.schema_version, 11);
        assert_eq!(st_rep.total_assets, 120);
        assert_eq!(st_rep.total_contents, 120);
        assert_eq!(st_rep.total_present_files, 120 + 60 + 30);
        assert_eq!(cov_rep.backed_up_contents, 60);
        assert_eq!(cov_rep.backed_up_2plus_contents, 30);
        assert_eq!(cov_rep.unbacked_contents, 60);
        assert_eq!(stats_rep.backed_up_contents, 60);
        assert_eq!(stats_rep.backed_up_2plus_domains, 30);

        // Cached reads match refreshed reports identically.
        assert_eq!(
            serde_json::to_value(db.status(None).unwrap()).unwrap(),
            serde_json::to_value(&st_rep).unwrap()
        );
        assert_eq!(
            serde_json::to_value(db.storage_coverage_matrix().unwrap()).unwrap(),
            serde_json::to_value(&cov_rep).unwrap()
        );
        assert_eq!(
            serde_json::to_value(db.stats(None).unwrap()).unwrap(),
            serde_json::to_value(&stats_rep).unwrap()
        );

        // Verify summary_cache.computed_at is strictly SQLite INTEGER (no temp triggers needed).
        let non_int_cache: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM summary_cache WHERE typeof(computed_at) <> 'integer'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(non_int_cache, 0);

        // B10-5 fixed 100-asset hot_pinned update (direct i64 updated_at, no temp triggers).
        let first_100 = &asset_ids[..100];
        let updated = db.set_asset_hot_pinned(first_100, true).unwrap();
        assert_eq!(updated, 100);
        let pinned_sum: i64 = db
            .conn()
            .query_row(
                "SELECT SUM(hot_pinned) FROM (SELECT hot_pinned FROM assets ORDER BY id LIMIT 100)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pinned_sum, 100);
        let non_int_updated: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM (SELECT updated_at FROM assets ORDER BY id LIMIT 100) WHERE typeof(updated_at) <> 'integer'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(non_int_updated, 0);

        // Cache was automatically invalidated by set_asset_hot_pinned's catalog_generation bump!
        assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_none());
    }

    #[test]
    fn cache_invalidates_on_override_and_membership_change_and_host_observation_is_explicit() {
        let db = V11Database::create_in_memory().unwrap();
        let sk = seed_storage(&db, "hot_1", "hot", 100, Some("pc-1"));
        let a1 = db.create_asset(&CreateAssetInput::default()).unwrap();
        let a2 = db.create_asset(&CreateAssetInput::default()).unwrap();
        let (c1, _) = seed_content_and_file(&db, sk, "inv1111", "2026/inv.jpg", a1.id, "jpg", 500);

        db.refresh_standard_summaries(None).unwrap();
        assert!(db.read_summary_cache::<StatsReport>("stats:default").unwrap().is_some());

        // 1. Metadata override invalidates summary_cache and updates stats camera bucket.
        db.set_user_override(
            a1.id,
            MetadataField::CameraModel,
            &MetadataValue::Text(Some("Leica M11".into())),
        )
        .unwrap();
        assert!(db.read_summary_cache::<StatsReport>("stats:default").unwrap().is_none());
        let stats_after_override = db.stats(None).unwrap();
        assert!(stats_after_override
            .by_camera
            .iter()
            .any(|b| b.label == "Leica M11" && b.count == 1));

        // 2. Refresh cache again, then move content c1 -> a2: cache invalidates!
        db.refresh_standard_summaries(None).unwrap();
        assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_some());
        db.assign_content_to_asset(c1, a2.id).unwrap();
        assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_none());

        // 3. Rating / pick_status / favorite validation & invalidation.
        db.refresh_standard_summaries(None).unwrap();
        assert!(db.set_asset_rating(a1.id, 6).is_err());
        assert!(db.set_asset_pick_status(a1.id, "starred").is_err());
        assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_some());
        db.set_asset_rating(a1.id, 5).unwrap();
        assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_none());
        db.set_asset_pick_status(a1.id, "picked").unwrap();
        db.set_asset_favorite(a1.id, true).unwrap();

        // 4. Intentional v11 host-scoped observation status: unobserved by default,
        //    never falling back to legacy_location.root_path, and live mount_probe updates
        //    reflect immediately even when summary_cache is warm.
        db.refresh_standard_summaries(None).unwrap();
        let status_unobs = db.status(Some("host-a")).unwrap();
        assert_eq!(status_unobs.storages[0].status, "unobserved");
        assert_eq!(status_unobs.storages[0].root_path, "");
        assert_eq!(status_unobs.storages[0].last_seen_at, None);

        db.conn()
            .execute(
                "INSERT INTO hosts (id, name, os, created_at, updated_at)
                 VALUES ('host-a', 'Workstation', 'windows', 1000, 1000)",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO storage_mounts (storage_key, host_id, root_path, created_at, updated_at)
                 VALUES (?1, 'host-a', 'D:/Photos', 1000, 1000)",
                params![sk],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO mount_probe (storage_key, host_id, probe_id, checked_at, state)
                 VALUES (?1, 'host-a', 'p1', 1700000000000000000, 'online')",
                params![sk],
            )
            .unwrap();
        // Warm cache still hits while reporting host-a's live observation!
        let status_host_a = db.status(Some("host-a")).unwrap();
        assert_eq!(status_host_a.storages[0].status, "online");
        assert_eq!(status_host_a.storages[0].root_path, "D:/Photos");
        assert!(status_host_a.storages[0].last_seen_at.is_some());
        let status_host_b = db.status(Some("host-b")).unwrap();
        assert_eq!(status_host_b.storages[0].status, "unobserved");
        assert_eq!(status_host_b.storages[0].root_path, "");
    }

    #[test]
    fn review_p1_added_since_and_updated_since_keyset_pagination_matches_unbounded_with_equal_timestamps() {
        let db = V11Database::create_in_memory().unwrap();
        let sk = seed_storage(&db, "hot_1", "hot", 100, Some("pc-1"));

        // 3 files with NULL captured_at and identical created_at/updated_at = 1000 ns,
        // plus 2 more files with newer timestamps to test mixed + tied ordering.
        for (i, (created_ns, updated_ns)) in [
            (1000i64, 1000i64),
            (1000, 1000),
            (1000, 1000),
            (2500, 1500),
            (2500, 3000),
        ]
        .into_iter()
        .enumerate()
        {
            let a = db.create_asset(&CreateAssetInput::default()).unwrap();
            db.conn()
                .execute(
                    "INSERT INTO contents (hash_algo, hash_hex, byte_size, media_kind, format, created_at)
                     VALUES ('blake3', ?1, 100, 'image', 'jpg', 1000)",
                    params![format!("ts{i:04}")],
                )
                .unwrap();
            let cid = db.conn().last_insert_rowid();
            db.assign_content_to_asset(cid, a.id).unwrap();
            db.conn()
                .execute(
                    "INSERT INTO files (
                        storage_key, rel_path, file_name, file_stem, ext, byte_size, mtime_ns,
                        content_id, asset_id, role, presence, created_at, updated_at
                     ) VALUES (?1, ?2, 'f.jpg', 'f', '.jpg', 100, 1000, ?3, ?4, 'original', 'present', ?5, ?6)",
                    params![sk, format!("2026/f{i}.jpg"), cid, a.id, created_ns, updated_ns],
                )
                .unwrap();
        }

        // Test BOTH added_since and updated_since with limit = 1: concatenated pages MUST equal unbounded find!
        for filter_base in [
            FindFilter {
                added_since: Some("1970-01-01T00:00:00Z".into()),
                ..Default::default()
            },
            FindFilter {
                updated_since: Some("1970-01-01T00:00:00Z".into()),
                ..Default::default()
            },
        ] {
            let expected_ids: Vec<i64> = db
                .find(&filter_base)
                .unwrap()
                .into_iter()
                .map(|r| r.file_id)
                .collect();
            assert_eq!(expected_ids.len(), 5);

            let mut paged_ids = Vec::new();
            let mut cursor: Option<FindCursor> = None;
            loop {
                let page = db
                    .find_page(&FindFilter {
                        limit: Some(1),
                        cursor: cursor.clone(),
                        ..filter_base.clone()
                    })
                    .unwrap();
                paged_ids.extend(page.items.iter().map(|r| r.file_id));
                if !page.has_more {
                    assert!(page.next_cursor.is_none());
                    break;
                }
                cursor = Some(FindCursor::decode(page.next_cursor.as_deref().unwrap()).unwrap());
                assert!(paged_ids.len() <= 5, "pagination loop exceeded total rows");
            }
            assert_eq!(paged_ids, expected_ids);
        }
    }

    #[test]
    fn review_p2_storage_config_add_and_tier_change_invalidate_standard_summary_cache() {
        use std::path::PathBuf;
        use wing_photovault_core::config::StorageConfig;
        use wing_photovault_core::model::{AccessMode, BackupMode, MediaType, StorageTier};

        let db = V11Database::create_in_memory().unwrap();
        let cfg_a = StorageConfig {
            id: "hot_a".into(),
            root: PathBuf::from("C:/Photos/A"),
            media: MediaType::Ssd,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            volume_id: None,
            failure_domain: Some("pc".into()),
            backup_domain: None,
            priority: Some(100),
            min_free_gb: None,
            io_workers: None,
            exclude_paths: Vec::new(),
            sealed: false,
        };
        let sk_a = db.upsert_storage_config(&cfg_a, false).unwrap();
        let a = db.create_asset(&CreateAssetInput::default()).unwrap();
        seed_content_and_file(&db, sk_a, "p2hash1", "2026/a.jpg", a.id, "jpg", 500);

        // Warm all 3 standard summaries.
        db.refresh_standard_summaries(None).unwrap();
        assert_eq!(db.status(None).unwrap().storages.len(), 1);
        assert_eq!(db.storage_coverage_matrix().unwrap().storages.len(), 1);
        assert_eq!(db.stats(None).unwrap().by_storage.len(), 1);

        // 1. Adding storage B via upsert_storage_config MUST invalidate summary_cache!
        let mut cfg_b = cfg_a.clone();
        cfg_b.id = "hot_b".into();
        cfg_b.root = PathBuf::from("C:/Photos/B");
        db.upsert_storage_config(&cfg_b, false).unwrap();
        assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_none());
        assert_eq!(db.status(None).unwrap().storages.len(), 2);
        assert_eq!(db.storage_coverage_matrix().unwrap().storages.len(), 2);
        assert_eq!(db.stats(None).unwrap().by_storage.len(), 2);

        // 2. Warm again, then change B's tier to Backup via upsert_storage_config:
        //    all 3 summaries MUST invalidate and match fresh recomputation!
        db.refresh_standard_summaries(None).unwrap();
        cfg_b.tier = StorageTier::Backup;
        cfg_b.backup_mode = BackupMode::Managed;
        cfg_b.failure_domain = Some("nas".into());
        db.upsert_storage_config(&cfg_b, false).unwrap();
        assert!(db.read_summary_cache::<StorageCoverageReport>("coverage").unwrap().is_none());

        let (st_now, cov_now, stats_now) = (
            db.status(None).unwrap(),
            db.storage_coverage_matrix().unwrap(),
            db.stats(None).unwrap(),
        );
        let refreshed = db.refresh_standard_summaries(None).unwrap();
        assert_eq!(
            serde_json::to_value((&st_now, &cov_now, &stats_now)).unwrap(),
            serde_json::to_value(&refreshed).unwrap()
        );
        assert!(cov_now
            .storages
            .iter()
            .any(|s| s.storage_id == "hot_b" && s.is_backup));
    }
}
