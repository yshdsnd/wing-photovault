use crate::database::Database;
use crate::error::DbResult;

use super::{JournalHealthReport, JournalReferenceMismatch};
/// Extract `uncleaned_tmp='...'` paths recorded by D8/D9 in `journal_history.error_message`.
pub(super) fn extract_uncleaned_tmp_markers(error_message: &str) -> Vec<String> {
    let mut out = Vec::new();
    let needle = "uncleaned_tmp='";
    let mut rest = error_message;
    while let Some(pos) = rest.find(needle) {
        let after = &rest[pos + needle.len()..];
        if let Some(end) = after.find('\'') {
            let val = &after[..end];
            if !val.is_empty() {
                out.push(val.to_string());
            }
            rest = &after[end + 1..];
        } else {
            break;
        }
    }
    out
}

pub(super) fn collect_reference_mismatches_scoped(
    db: &Database,
    op_group_id: Option<&str>,
) -> DbResult<Vec<JournalReferenceMismatch>> {
    let mut sql = String::from(
        "SELECT h.id,
                h.host_id, p.host_id,
                h.asset_id, p.asset_id,
                h.file_id, p.file_id,
                h.src_storage_id, sc_src.storage_key, p.src_key,
                h.dst_storage_id, sc_dst.storage_key, p.dst_key
         FROM journal_history h
         JOIN journal_pending p ON p.id = h.id
         LEFT JOIN storage_config sc_src ON sc_src.id = h.src_storage_id
         LEFT JOIN storage_config sc_dst ON sc_dst.id = h.dst_storage_id
         WHERE h.state IN ('planned', 'copied', 'verified')",
    );
    let mut binds: Vec<rusqlite::types::Value> = Vec::new();
    if let Some(gid) = op_group_id {
        sql.push_str(" AND h.op_group_id = ?");
        binds.push(gid.to_string().into());
    }
    sql.push_str(" ORDER BY h.id ASC");

    let mut stmt = db.conn().prepare(&sql)?;
    let mut rows = stmt.query(rusqlite::params_from_iter(binds))?;
    let mut mismatches = Vec::new();
    while let Some(r) = rows.next()? {
        let id: i64 = r.get(0)?;
        let h_host: Option<String> = r.get(1)?;
        let p_host: Option<String> = r.get(2)?;
        if h_host != p_host {
            mismatches.push(JournalReferenceMismatch {
                journal_id: id,
                field: "host_id".to_string(),
                history_value: format!("{h_host:?}"),
                pending_value: format!("{p_host:?}"),
            });
        }
        let h_asset: Option<i64> = r.get(3)?;
        let p_asset: Option<i64> = r.get(4)?;
        if h_asset != p_asset {
            mismatches.push(JournalReferenceMismatch {
                journal_id: id,
                field: "asset_id".to_string(),
                history_value: format!("{h_asset:?}"),
                pending_value: format!("{p_asset:?}"),
            });
        }
        let h_file: Option<i64> = r.get(5)?;
        let p_file: Option<i64> = r.get(6)?;
        if h_file != p_file {
            mismatches.push(JournalReferenceMismatch {
                journal_id: id,
                field: "file_id".to_string(),
                history_value: format!("{h_file:?}"),
                pending_value: format!("{p_file:?}"),
            });
        }
        let h_src_id: Option<String> = r.get(7)?;
        let h_src_key: Option<i64> = r.get(8)?;
        let p_src_key: Option<i64> = r.get(9)?;
        if h_src_id.is_some() != p_src_key.is_some() || h_src_key != p_src_key {
            mismatches.push(JournalReferenceMismatch {
                journal_id: id,
                field: "src_storage".to_string(),
                history_value: format!("{h_src_id:?} (key={h_src_key:?})"),
                pending_value: format!("{p_src_key:?}"),
            });
        }
        let h_dst_id: Option<String> = r.get(10)?;
        let h_dst_key: Option<i64> = r.get(11)?;
        let p_dst_key: Option<i64> = r.get(12)?;
        if h_dst_id.is_some() != p_dst_key.is_some() || h_dst_key != p_dst_key {
            mismatches.push(JournalReferenceMismatch {
                journal_id: id,
                field: "dst_storage".to_string(),
                history_value: format!("{h_dst_id:?} (key={h_dst_key:?})"),
                pending_value: format!("{p_dst_key:?}"),
            });
        }
    }
    Ok(mismatches)
}

pub(super) fn check_journal_health(db: &Database) -> DbResult<JournalHealthReport> {
    check_journal_health_scoped(db, None)
}

pub(super) fn check_journal_health_scoped(
    db: &Database,
    op_group_id: Option<&str>,
) -> DbResult<JournalHealthReport> {
    let consistency = match op_group_id {
        Some(gid) => db.verify_journal_pending_consistency_for_group(gid)?,
        None => db.verify_journal_pending_consistency()?,
    };
    let reference_mismatches = collect_reference_mismatches_scoped(db, op_group_id)?;
    let failed_journal_count: i64 = match op_group_id {
        Some(gid) => db.conn.query_row(
            "SELECT COUNT(*) FROM journal_history WHERE state = 'failed' AND op_group_id = ?1",
            rusqlite::params![gid],
            |r| r.get(0),
        )?,
        None => db.conn.query_row(
            "SELECT COUNT(*) FROM journal_history WHERE state = 'failed'",
            [],
            |r| r.get(0),
        )?,
    };

    let mut blocking_reasons = Vec::new();
    if !consistency.only_in_history.is_empty() {
        blocking_reasons.push(format!(
            "open journal_history entry/entries missing journal_pending: {:?}",
            consistency.only_in_history
        ));
    }
    if !consistency.only_in_pending.is_empty() {
        blocking_reasons.push(format!(
            "stray journal_pending entry/entries with non-open journal_history: {:?}",
            consistency.only_in_pending
        ));
    }
    if !reference_mismatches.is_empty() {
        blocking_reasons.push(format!(
            "{} reference mismatch(es) between journal_history and journal_pending",
            reference_mismatches.len()
        ));
    }
    if !consistency.open_history_ids.is_empty() {
        blocking_reasons.push(format!(
            "{} unresolved open journal operation(s): {:?}",
            consistency.open_history_ids.len(),
            consistency.open_history_ids
        ));
    }

    let ready = blocking_reasons.is_empty();
    Ok(JournalHealthReport {
        ready,
        open_journal_count: consistency.open_history_ids.len(),
        pending_journal_count: consistency.pending_ids.len(),
        failed_journal_count: failed_journal_count as usize,
        consistency,
        reference_mismatches,
        blocking_reasons,
    })
}