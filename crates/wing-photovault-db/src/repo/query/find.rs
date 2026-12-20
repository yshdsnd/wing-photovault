use rusqlite::params;

use crate::error::{DbError, DbResult};
use crate::model::{FindCursor, FindFilter, FindPage, FindRow};
use crate::repo::time::{format_utc_ns, parse_rfc3339_utc_input};
use crate::Database;

const FIND_PROBE_ASSETS: i64 = 2048;

const FIND_PROJECTION: &str = "f.id, f.asset_id, a.public_id, sc.id, f.rel_path, f.role,
                    COALESCE(c.format, f.ext), f.byte_size,
                    a.captured_at, a.camera_model, a.lens_model,
                    a.focal_length_mm, a.focal_length_35mm, a.f_number, a.shutter_speed_str, a.iso,
                    a.duration_ms, a.fps, f.presence, f.created_at, f.updated_at";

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

struct ResolvedFindStorageKeys {
    storage_key: Option<i64>,
    on_storage_keys: Vec<i64>,
    not_on_storage_keys: Vec<i64>,
}

fn empty_page() -> FindPage {
    FindPage {
        items: Vec::new(),
        has_more: false,
        next_cursor: None,
    }
}

impl Database {
    /// Return all matching rows for `filter` (convenience wrapper around `find_page`).
    pub fn find(&self, filter: &FindFilter) -> DbResult<Vec<FindRow>> {
        Ok(self.find_page(filter)?.items)
    }

    /// Keyset-paginated search over `files`, ordered by
    /// `COALESCE(a.captured_at, '') DESC, f.id ASC` (or `f.created_at DESC, f.id DESC` /
    /// `f.updated_at DESC, f.id DESC` when `cursor.is_none()` and `added_since`/`updated_since` is set).
    ///
    /// Resolves public `storage_id`s via `storage_config` and compares `added_since`/`updated_since`
    /// directly against `i64` UTC nanosecond timestamps (no temp views or temp triggers).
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

    fn resolve_find_storage_keys(
        &self,
        filter: &FindFilter,
    ) -> DbResult<Option<ResolvedFindStorageKeys>> {
        let storage_key = match &filter.storage_id {
            Some(label) => match self.resolve_storage_key(label)? {
                Some(k) => Some(k),
                None => return Ok(None),
            },
            None => None,
        };
        let mut on_storage_keys = Vec::with_capacity(filter.on_storages.len());
        for st in &filter.on_storages {
            let trimmed = st.trim();
            if trimmed.is_empty() {
                continue;
            }
            match self.resolve_storage_key(trimmed)? {
                Some(k) => on_storage_keys.push(k),
                None => return Ok(None),
            }
        }
        let mut not_on_storage_keys = Vec::with_capacity(filter.not_on_storages.len());
        for st in &filter.not_on_storages {
            let trimmed = st.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(k) = self.resolve_storage_key(trimmed)? {
                not_on_storage_keys.push(k);
            }
        }
        Ok(Some(ResolvedFindStorageKeys {
            storage_key,
            on_storage_keys,
            not_on_storage_keys,
        }))
    }

    fn query_find_page(&self, filter: &FindFilter, plan: FindPlan<'_>) -> DbResult<FindPage> {
        let Some(keys) = self.resolve_find_storage_keys(filter)? else {
            return Ok(empty_page());
        };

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
        let effective_limit = filter.limit.filter(|&l| l > 0);
        let mut bind_values: Vec<rusqlite::types::Value> = Vec::new();
        let mut sql = build_find_base_sql(filter, plan, effective_limit, &mut bind_values);

        append_find_filters(
            filter,
            &keys,
            added_since_ns,
            updated_since_ns,
            &mut sql,
            &mut bind_values,
        )?;
        if let Some(cursor) = &filter.cursor {
            append_cursor_clause(cursor, sort_mode, &mut sql, &mut bind_values)?;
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
                 SELECT {FIND_PROJECTION} FROM selected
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
            rows_with_ts
                .last()
                .map(|(last, created_at_ns, updated_at_ns)| {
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
}

fn build_find_base_sql(
    filter: &FindFilter,
    plan: FindPlan<'_>,
    effective_limit: Option<i64>,
    bind_values: &mut Vec<rusqlite::types::Value>,
) -> String {
    let content_join = if filter.format.is_some() {
        "LEFT JOIN contents c ON c.id = f.content_id"
    } else {
        ""
    };
    if plan == FindPlan::DatedPrefix {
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
                FIND_PROJECTION
            },
        )
    }
}

fn append_find_filters(
    filter: &FindFilter,
    keys: &ResolvedFindStorageKeys,
    added_since_ns: Option<i64>,
    updated_since_ns: Option<i64>,
    sql: &mut String,
    bind_values: &mut Vec<rusqlite::types::Value>,
) -> DbResult<()> {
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

    if let Some(sk) = keys.storage_key {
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
        sql,
        bind_values,
        "f.rel_path",
        filter
            .path_prefix
            .as_deref()
            .map(|p| p.trim_start_matches("./")),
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
    for &sk in &keys.on_storage_keys {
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
    for &sk in &keys.not_on_storage_keys {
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
    Ok(())
}

fn append_cursor_clause(
    cursor: &FindCursor,
    sort_mode: FindSortMode,
    sql: &mut String,
    bind_values: &mut Vec<rusqlite::types::Value>,
) -> DbResult<()> {
    match sort_mode {
        FindSortMode::Added => {
            let cur_ns = parse_rfc3339_utc_input(&cursor.captured_at)?;
            sql.push_str(" AND (f.created_at < ? OR (f.created_at = ? AND f.id < ?))");
            bind_values.push(cur_ns.into());
            bind_values.push(cur_ns.into());
            bind_values.push(cursor.file_id.into());
        }
        FindSortMode::Updated => {
            let cur_ns = parse_rfc3339_utc_input(&cursor.captured_at)?;
            sql.push_str(" AND (f.updated_at < ? OR (f.updated_at = ? AND f.id < ?))");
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
    Ok(())
}
