use std::collections::HashMap;

use rusqlite::{params, Transaction, TransactionBehavior};
use wing_photovault_core::metadata::split_lens_extender;

use crate::error::DbResult;
use crate::model::{
    BucketCount, StatsFilter, StatsReport, StatusReport, StorageCoverageReport,
    StorageCoverageStorage, StorageStatsRow,
};
use crate::repo::schema::read_and_validate_catalog_generation;
use crate::repo::time::format_utc_ns;
use crate::Database;

use super::coverage::{bits, finish_coverage};

#[derive(Default)]
struct Copies {
    files: i64,
    bytes: i64,
    locations: u64,
    domains: u64,
}

fn overlay_host_observations(
    rows: &mut [StorageStatsRow],
    live_meta: &[(i64, StorageStatsRow)],
) {
    // Older cache entries were written in priority order. Keep the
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

impl Database {
    /// Compute and cache all 3 standard summaries (`status`, `coverage`, `stats:default`) in one
    /// single-pass scan over `files` and `contents`, writing `summary_cache.computed_at` directly
    /// as `i64` UTC nanoseconds.
    ///
    /// - Storage `root_path`, `status`, and `last_seen_at` are host-scoped via `storage_mounts`
    ///   and `mount_probe` (`retired = 1` -> `"retired"`, no probe -> `"unobserved"`).
    /// - Never falls back to `legacy_location.root_path`.
    pub fn refresh_standard_summaries(
        &self,
    ) -> DbResult<(StatusReport, StorageCoverageReport, StatsReport)> {
        let host_id = self.host.as_deref();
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

    pub fn status(&self) -> DbResult<StatusReport> {
        let host_id = self.host.as_deref();
        if let Some(mut cached) = self.read_summary_cache::<StatusReport>("status")? {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
            let live = self.load_storage_stats_in_tx(&tx, host_id, false)?;
            overlay_host_observations(&mut cached.storages, &live);
            return Ok(cached);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        self.status_uncached_in_tx(&tx, host_id)
    }

    pub fn stats(&self) -> DbResult<StatsReport> {
        let host_id = self.host.as_deref();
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

    pub fn stats_filtered(&self, filter: &StatsFilter) -> DbResult<StatsReport> {
        let host_id = self.host.as_deref();
        if filter.is_default() {
            return self.stats();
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
}

fn build_asset_where(filter: &StatsFilter) -> (String, Vec<rusqlite::types::Value>) {
    let mut clauses = Vec::new();
    let mut binds: Vec<rusqlite::types::Value> = Vec::new();
    if let Some(y) = filter
        .year
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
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
