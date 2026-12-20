use rusqlite::{params, Transaction, TransactionBehavior};

use crate::error::{DbError, DbResult};
use crate::repo::assets::bump_catalog_generation;
use crate::repo::time::now_utc_ns;
use crate::Database;

impl Database {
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
            bump_catalog_generation(&tx)?;
        }
        tx.commit()?;
        Ok(updated)
    }

    fn update_single_asset_curation<V: rusqlite::ToSql>(
        &self,
        sql: &str,
        asset_id: i64,
        value: V,
    ) -> DbResult<()> {
        let now = now_utc_ns()?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let n = tx.execute(sql, params![value, now, asset_id])?;
        if n == 0 {
            return Err(DbError::InvalidInput(format!(
                "unknown live asset #{asset_id}"
            )));
        }
        bump_catalog_generation(&tx)?;
        tx.commit()?;
        Ok(())
    }

    /// Update `assets.rating` (`0..=5`) for a live Asset with `updated_at = now_utc_ns()`
    /// and bump `catalog_generation`.
    pub fn set_asset_rating(&self, asset_id: i64, rating: i64) -> DbResult<()> {
        if !(0..=5).contains(&rating) {
            return Err(DbError::InvalidInput(format!(
                "invalid rating {rating}: expected 0..=5"
            )));
        }
        self.update_single_asset_curation(
            "UPDATE assets SET rating = ?1, updated_at = ?2 WHERE id = ?3",
            asset_id,
            rating,
        )
    }

    /// Update `assets.pick_status` (`unreviewed` / `picked` / `rejected`) for a live Asset
    /// with `updated_at = now_utc_ns()` and bump `catalog_generation`.
    pub fn set_asset_pick_status(&self, asset_id: i64, pick_status: &str) -> DbResult<()> {
        if !matches!(pick_status, "unreviewed" | "picked" | "rejected") {
            return Err(DbError::InvalidInput(format!(
                "invalid pick_status '{pick_status}': expected unreviewed, picked, or rejected"
            )));
        }
        self.update_single_asset_curation(
            "UPDATE assets SET pick_status = ?1, updated_at = ?2 WHERE id = ?3",
            asset_id,
            pick_status,
        )
    }

    /// Update `assets.is_favorite` for a live Asset with `updated_at = now_utc_ns()`
    /// and bump `catalog_generation`.
    pub fn set_asset_favorite(&self, asset_id: i64, is_favorite: bool) -> DbResult<()> {
        self.update_single_asset_curation(
            "UPDATE assets SET is_favorite = ?1, updated_at = ?2 WHERE id = ?3",
            asset_id,
            i64::from(is_favorite),
        )
    }
}
