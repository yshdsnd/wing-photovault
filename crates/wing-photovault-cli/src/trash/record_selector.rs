use std::collections::BTreeSet;

use anyhow::{Context, Result};
use chrono::{Duration as ChronoDuration, Utc};
use wing_photovault_db::{Database, QuarantineRecordRow, TrashRecordRow};

const MAX_SPEC_IDS: usize = 100_000;

/// Parse a record ID specification supporting single IDs, ranges, and comma-separated lists
/// (e.g. `"12"`, `"1-5"`, `"1-3,7,10-12"`). Returns sorted, deduplicated positive IDs.
pub(crate) fn parse_id_spec(spec: &str) -> Result<Vec<i64>> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        anyhow::bail!("empty ID specification (expected e.g. `12` or `1-5,10`)");
    }
    let mut ids = BTreeSet::new();
    for part in trimmed.split(',') {
        let token = part.trim();
        if token.is_empty() {
            anyhow::bail!("empty token in ID specification `{spec}`");
        }
        if let Some((start_s, end_s)) = token.split_once('-') {
            let start: i64 = start_s
                .trim()
                .parse()
                .with_context(|| format!("invalid range start in `{token}`"))?;
            let end: i64 = end_s
                .trim()
                .parse()
                .with_context(|| format!("invalid range end in `{token}`"))?;
            if start <= 0 || end <= 0 {
                anyhow::bail!("record IDs must be positive integers in `{token}`");
            }
            if start > end {
                anyhow::bail!("invalid descending range `{token}` (start > end)");
            }
            let span = (end - start) as u64 + 1;
            if ids.len() as u64 + span > MAX_SPEC_IDS as u64 {
                anyhow::bail!(
                    "ID specification `{spec}` expands to more than {MAX_SPEC_IDS} IDs (refused)"
                );
            }
            for id in start..=end {
                ids.insert(id);
            }
        } else {
            let id: i64 = token
                .parse()
                .with_context(|| format!("invalid record ID `{token}`"))?;
            if id <= 0 {
                anyhow::bail!("record IDs must be positive integers (got `{token}`)");
            }
            ids.insert(id);
        }
    }
    if ids.is_empty() {
        anyhow::bail!("no record IDs parsed from `{spec}`");
    }
    Ok(ids.into_iter().collect())
}

pub(crate) fn compute_trash_expires_at(retention_days: u32) -> Option<String> {
    if retention_days == 0 {
        None
    } else {
        Some((Utc::now() + ChronoDuration::days(i64::from(retention_days))).to_rfc3339())
    }
}

/// Select active (`status == "quarantined"`) quarantine records either for all records
/// (`all == true`) or by a parsed ID spec (`spec`), failing closed on missing or non-active IDs.
pub(crate) fn select_active_quarantine_records(
    db: &Database,
    spec: Option<&str>,
    all: bool,
) -> Result<Vec<QuarantineRecordRow>> {
    if all {
        Ok(db.list_quarantine_records(true, None)?)
    } else {
        let ids = parse_id_spec(spec.unwrap_or(""))?;
        let mut selected = Vec::with_capacity(ids.len());
        for qid in ids {
            match db.get_quarantine_record(qid)? {
                Some(r) if r.status == "quarantined" => selected.push(r),
                Some(r) => anyhow::bail!("quarantine record #{qid} is already '{}'", r.status),
                None => anyhow::bail!("quarantine record #{qid} not found"),
            }
        }
        Ok(selected)
    }
}

/// Select active (`status == "trashed"`) trash records by a parsed ID spec,
/// failing closed on missing or non-active IDs.
pub(crate) fn select_active_trash_records_by_spec(
    db: &Database,
    spec: &str,
) -> Result<Vec<TrashRecordRow>> {
    let ids = parse_id_spec(spec)?;
    let mut selected = Vec::with_capacity(ids.len());
    for tid in ids {
        match db.get_trash_record(tid)? {
            Some(r) if r.status == "trashed" => selected.push(r),
            Some(r) => anyhow::bail!("trash record #{tid} is already '{}'", r.status),
            None => anyhow::bail!("trash record #{tid} not found"),
        }
    }
    Ok(selected)
}

#[cfg(test)]
mod tests;
