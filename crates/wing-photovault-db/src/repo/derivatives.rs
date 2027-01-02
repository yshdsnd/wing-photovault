mod classify;
mod jpeg_to_jpeg;
mod matching;
mod raw_to_jpeg;
mod report;
mod unlink;
mod video_to_video;

use std::collections::BTreeSet;

use rusqlite::{params, Connection};
use uuid::Uuid;

use crate::error::{DbError, DbResult};
use crate::model::{
    DerivativeLinkOptions, DerivativeLinkReport, UnlinkDerivativePlan, UnlinkDerivativeResult,
};
use crate::Database;

const DERIVATIVE_FILES: &str = "SELECT f.id, f.asset_id, (SELECT id FROM storage_config WHERE storage_key=f.storage_key), f.rel_path, f.file_stem,
                        COALESCE(c.format, ''), COALESCE(c.media_kind, ''), f.byte_size
                 FROM files f
                 LEFT JOIN contents c ON c.id = f.content_id
                 WHERE f.presence = 'present'
                   AND f.asset_id IS NOT NULL
                   AND f.role != 'sidecar'";

fn plan_derivatives(
    conn: &Connection,
    files_sql: &str,
    opts: &DerivativeLinkOptions,
) -> DbResult<DerivativeLinkReport> {
    let mut candidates = classify::load_and_classify(conn, files_sql)?;
    let ctx = report::PlanContext::new(opts)?;

    let mut report = DerivativeLinkReport {
        dry_run: opts.dry_run,
        scanned_jpeg_assets: candidates
            .jpg_only
            .iter()
            .filter(|j| ctx.in_storage_scope(j))
            .count() as u64,
        scanned_video_assets: 0,
        ..Default::default()
    };

    // Phase 1: JPEG-only -> RAW-backed Original Asset
    let handled_ids = raw_to_jpeg::plan_raw_to_jpeg(&candidates, &ctx, &mut report);

    // Phase 2: Remaining JPEG-only -> JPEG-only (same captured_at + compatible + stem-related)
    if opts.include_jpeg_to_jpeg {
        jpeg_to_jpeg::plan_jpeg_to_jpeg(&candidates, &handled_ids, &ctx, &mut report);
    }

    // Phase 3: Video-only -> Video-only derivatives (e.g. transcoded `.mp4` -> original `.MOV`/`.AVI`)
    if opts.include_video_to_video && candidates.video_only.len() >= 2 {
        video_to_video::plan_video_to_video(&mut candidates.video_only, &ctx, &mut report);
    }

    Ok(report)
}

impl Database {
    pub fn plan_derivative_jpegs(
        &self,
        opts: &DerivativeLinkOptions,
    ) -> DbResult<DerivativeLinkReport> {
        plan_derivatives(&self.conn, DERIVATIVE_FILES, opts)
    }
    pub fn plan_unlink_derivative(&self, id: i64, all: bool) -> DbResult<UnlinkDerivativePlan> {
        unlink::plan_unlink(&self.conn, id, all)
    }
    pub fn unlink_derivative_file_with_scope(
        &mut self,
        id: i64,
        all: bool,
    ) -> DbResult<UnlinkDerivativeResult> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let plan = unlink::plan_unlink(&tx, id, all)?;
        let cid = plan
            .content_id
            .ok_or_else(|| DbError::InvalidInput("missing derivative content".into()))?;
        tx.execute(
            "INSERT INTO assets(public_id,created_at,updated_at) VALUES(?1,?2,?2)",
            params![Uuid::now_v7().to_string(), crate::repo::now_utc_ns()?],
        )?;
        let new_asset_id = tx.last_insert_rowid();
        tx.execute(
            "DELETE FROM chosen WHERE asset_id=?1 AND content_id=?2",
            params![plan.old_asset_id, cid],
        )?;
        if tx.execute(
            "UPDATE asset_contents SET asset_id=?1 WHERE asset_id=?2 AND content_id=?3",
            params![new_asset_id, plan.old_asset_id, cid],
        )? != 1
        {
            return Err(DbError::InvalidInput("changed membership".into()));
        }
        for (table, role) in [("files", "role"), ("retained", "restore_role")] {
            tx.execute(&format!("UPDATE {table} SET {role}=CASE WHEN storage_key IN(SELECT storage_key FROM storage_config WHERE tier='backup') THEN 'backup' ELSE 'original' END WHERE {role}='exported' AND content_id=?1 AND asset_id=?2"),params![cid,new_asset_id])?;
        }
        for aid in [new_asset_id, plan.old_asset_id] {
            crate::repo::metadata::recompute_asset_metadata_in_tx(&tx, aid, true)?;
        }
        crate::repo::assets::bump_catalog_generation(&tx)?;
        tx.commit()?;
        Ok(UnlinkDerivativeResult {
            file_id: id,
            storage_id: plan.storage_id,
            rel_path: plan.rel_path,
            old_asset_id: plan.old_asset_id,
            new_asset_id,
            affected_files: plan.affected_files,
        })
    }
    pub fn link_derivative_jpegs(
        &mut self,
        opts: &DerivativeLinkOptions,
    ) -> DbResult<DerivativeLinkReport> {
        if opts.dry_run {
            return self.plan_derivative_jpegs(opts);
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let report = plan_derivatives(&tx, DERIVATIVE_FILES, opts)?;
        for m in &report.matches {
            tx.execute("UPDATE files SET role='exported' WHERE asset_id=?1 AND role NOT IN ('sidecar','deleted','trashed','quarantined')",[m.derivative_asset_id])?;
            tx.execute("UPDATE retained SET restore_role='exported' WHERE asset_id=?1 AND restore_role<>'sidecar'",[m.derivative_asset_id])?;
            crate::Database::merge_in_tx(&tx, m.derivative_asset_id, m.target_asset_id)?;
        }
        let mut affected_storage_ids = BTreeSet::new();
        if !report.matches.is_empty() {
            let target_asset_ids: BTreeSet<i64> =
                report.matches.iter().map(|m| m.target_asset_id).collect();
            let mut stmt = tx.prepare(
                "SELECT DISTINCT sc.id
                 FROM files f
                 JOIN storage_config sc ON sc.storage_key = f.storage_key
                 WHERE f.asset_id = ?1 AND f.presence = 'present'",
            )?;
            for aid in target_asset_ids {
                let rows = stmt.query_map([aid], |r| r.get::<_, String>(0))?;
                for row in rows {
                    affected_storage_ids.insert(row?);
                }
            }
        }
        tx.commit()?;
        for storage_id in affected_storage_ids {
            let _ = self.link_sidecar_files(&storage_id)?;
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests;
