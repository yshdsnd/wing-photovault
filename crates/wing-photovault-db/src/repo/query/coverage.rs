use std::collections::{HashMap, HashSet};

use rusqlite::{Transaction, TransactionBehavior};

use crate::error::DbResult;
use crate::model::{StorageCoverageReport, StorageCoverageSegment, StorageCoverageStorage};
use crate::Database;

pub(super) fn bits(mut mask: u64) -> impl Iterator<Item = usize> {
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
    pub fn storage_coverage_matrix(&self) -> DbResult<StorageCoverageReport> {
        if let Some(cached) = self.read_summary_cache::<StorageCoverageReport>("coverage")? {
            return Ok(cached);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        self.storage_coverage_matrix_uncached_in_tx(&tx)
    }

    pub(super) fn load_coverage_storages_in_tx(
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
