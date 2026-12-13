//! Full refresh only. Partial refreshes and filtered queries keep their SQL paths.
use super::*;

#[derive(Default)]
struct Copies {
    files: i64,
    bytes: i64,
    locations: u64,
    domains: u64,
}

type StandardReports = (StatusReport, StorageCoverageReport, StatsReport);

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

impl Database {
    /// Count physical files once, then fold their distinct contents into the
    /// logical backup domains and the non-quarantined coverage matrix.
    pub(super) fn combined_summaries(&self) -> DbResult<Option<StandardReports>> {
        // Release the read snapshot before the generation-checked cache write.
        let _snapshot = self
            .conn
            .is_autocommit()
            .then(|| self.conn.unchecked_transaction())
            .transpose()?;
        let mut locations = self.coverage_storages()?;
        // Keep the memory cost bounded. Wider catalogs use the SQL implementation.
        let total_contents: i64 =
            self.conn
                .query_row("SELECT count(*) FROM contents", [], |r| r.get(0))?;
        if locations.len() > u64::BITS as usize
            || total_contents > 1_000_000
            || locations.iter().any(|s| s.storage_id.contains(','))
        {
            return Ok(None);
        }
        let mut copies = HashMap::<i64, Copies>::new();
        if copies.try_reserve(total_contents as usize).is_err() {
            return Ok(None);
        }
        let mut status = StatusReport {
            schema_version: self.conn.query_row(
                "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
                [],
                |r| r.get(0),
            )?,
            total_assets: self
                .conn
                .query_row("SELECT count(*) FROM assets", [], |r| r.get(0))?,
            total_contents,
            total_present_files: 0,
            total_missing_files: 0,
            total_present_bytes: 0,
            storages: self.storage_stats(false)?,
        };
        let mut domains: Vec<BucketCount> = Vec::new();
        let mut lookup = HashMap::new();
        for (index, storage) in status.storages.iter().enumerate() {
            let mut location_bit = 0;
            let mut domain_bit = 0;
            if let Some(i) = locations
                .iter()
                .position(|s| s.storage_id == storage.storage_id)
            {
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
            lookup.insert(
                storage.storage_id.as_bytes().to_vec(),
                (index, location_bit, domain_bit),
            );
        }

        #[cfg(test)]
        let packed = workloads::storage_lookup(&self.conn, &lookup)?;
        let mut formats = HashMap::<String, (i64, i64)>::new();
        {
            // The presence indexes don't cover size and role. Scan in rowid order.
            let mut stmt = self.conn.prepare(
                "SELECT storage_id, presence = 'present', byte_size, content_id, role != 'quarantined'
                 FROM files NOT INDEXED WHERE presence IN ('present','missing')"
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let storage = row.get_ref(0)?;
                let entry = storage.as_bytes().ok().and_then(|id| lookup.get(id));
                #[cfg(test)]
                let entry = match storage {
                    rusqlite::types::ValueRef::Integer(key) => packed.get(&key),
                    _ => entry,
                };
                let Some(&(index, location, domain)) = entry else {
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
        let mut backed_up = 0;
        let mut multiple = 0;
        let mut combinations = HashMap::<u64, (u64, u64)>::new();
        {
            let mut stmt = self.conn.prepare(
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
            return Ok(None); // Broken content references: preserve SQL semantics.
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
        let (by_camera, by_lens) = self.gear_buckets(&StatsFilter::default())?;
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
            Self::finish_coverage(locations, groups),
            stats,
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compare(db: &Database, fast: bool) {
        let expected = serde_json::to_value((
            db.status_uncached().unwrap(),
            db.storage_coverage_matrix_uncached().unwrap(),
            db.stats_filtered_uncached(&StatsFilter::default()).unwrap(),
        ))
        .unwrap();
        let reports = db.combined_summaries().unwrap();
        assert_eq!(reports.is_some(), fast);
        if let Some(reports) = reports {
            assert_eq!(serde_json::to_value(reports).unwrap(), expected);
        }
        db.bump_catalog_generation().unwrap();
        db.refresh_standard_summaries().unwrap();
        assert_eq!(
            serde_json::to_value((
                db.read_summary_cache::<StatusReport>("status")
                    .unwrap()
                    .unwrap(),
                db.read_summary_cache::<StorageCoverageReport>("coverage")
                    .unwrap()
                    .unwrap(),
                db.read_summary_cache::<StatsReport>("stats:default")
                    .unwrap()
                    .unwrap(),
            ))
            .unwrap(),
            expected
        );
    }

    #[test]
    fn full_refresh_matches_independent_queries() {
        let mut db = Database::open_in_memory().unwrap();
        compare(&db, true);
        db.seed_synthetic_benchmark(12).unwrap();
        db.conn
            .execute_batch(
                "UPDATE storages SET tier='backup', backup_domain='shared';
             UPDATE files SET content_id=1 WHERE id <= 4;
             UPDATE files SET presence='missing' WHERE id=5;
             UPDATE files SET role='quarantined' WHERE id=6;
             UPDATE files SET content_id=NULL WHERE id=7;
             UPDATE contents SET format='test' WHERE id=1;",
            )
            .unwrap();
        compare(&db, true);
        db.conn
            .execute_batch("UPDATE storages SET backup_domain='other' WHERE id='ssd_hot_bench'")
            .unwrap();
        compare(&db, true);
        db.conn
            .execute_batch("UPDATE storages SET tier='quarantine' WHERE id='ssd_hot_bench'")
            .unwrap();
        compare(&db, true);
    }

    #[test]
    fn wide_catalog_uses_sql() {
        let mut db = Database::open_in_memory().unwrap();
        db.seed_synthetic_benchmark(8).unwrap();
        db.conn
            .execute_batch(
                "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<63)
             INSERT INTO storages(id,root_path,media_type,tier,created_at,updated_at)
             SELECT 'extra'||i,'/'||i,'hdd','backup','','' FROM n;",
            )
            .unwrap();
        compare(&db, false);
    }
}
