use std::collections::BTreeMap;

use rusqlite::{params, Transaction, TransactionBehavior};

use super::representative::{load_asset_exif_and_protection, recompute_asset_metadata_in_tx};
use super::types::{MetadataField, MetadataOverrideRow, MetadataValue, RecomputeAssetReport};
use crate::error::{DbError, DbResult};
use crate::repo::assets::bump_catalog_generation;
use crate::repo::time::now_utc_ns;
use crate::Database;

pub(super) fn load_overrides_typed(
    tx: &Transaction<'_>,
    asset_id: i64,
) -> DbResult<(
    BTreeMap<MetadataField, MetadataValue>,
    BTreeMap<MetadataField, MetadataValue>,
)> {
    let mut stmt = tx.prepare(
        "SELECT field, origin, value_json FROM metadata_overrides WHERE asset_id = ?1",
    )?;
    let mut user_map = BTreeMap::new();
    let mut legacy_map = BTreeMap::new();
    let row_label = format!("asset#{asset_id}");
    let mut rows = stmt.query(params![asset_id])?;
    while let Some(r) = rows.next()? {
        let field_str: String = r.get(0)?;
        let origin: String = r.get(1)?;
        let value_json: String = r.get(2)?;
        let field = MetadataField::parse(&field_str)?;
        let val = MetadataValue::from_json_str(field, &value_json, &row_label)?;
        match origin.as_str() {
            "user" => {
                user_map.insert(field, val);
            }
            "legacy" => {
                legacy_map.insert(field, val);
            }
            other => {
                return Err(DbError::UnsupportedSchema(format!(
                    "unexpected metadata_overrides.origin '{other}' for {row_label}"
                )));
            }
        }
    }
    Ok((user_map, legacy_map))
}

impl Database {
    /// List all `metadata_overrides` rows (`user` and `legacy`) for `asset_id`.
    pub fn list_metadata_overrides(&self, asset_id: i64) -> DbResult<Vec<MetadataOverrideRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT asset_id, field, origin, value_json, updated_at
             FROM metadata_overrides
             WHERE asset_id = ?1
             ORDER BY field ASC, origin ASC",
        )?;
        let rows = stmt
            .query_map(params![asset_id], |r| {
                Ok(MetadataOverrideRow {
                    asset_id: r.get(0)?,
                    field: r.get(1)?,
                    origin: r.get(2)?,
                    value_json: r.get(3)?,
                    updated_at: r.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Apply a user metadata override (`origin = 'user'`) for `field` on `asset_id`.
    ///
    /// - Never modifies `content_metadata.raw_json`.
    /// - If `assets.legacy_protected == 1` and no `legacy` row exists for `field` yet, snapshots
    ///   the pre-edit effective value into `origin = 'legacy'` before writing `origin = 'user'`
    ///   so clearing the user override later returns to the protected legacy value.
    pub fn set_user_override(
        &self,
        asset_id: i64,
        field: MetadataField,
        value: &MetadataValue,
    ) -> DbResult<RecomputeAssetReport> {
        let row_label = format!("asset#{asset_id}");
        let value_json = value.validate_and_to_json(field, &row_label)?;
        let now = now_utc_ns()?;

        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let (legacy_protected, old_effective) = load_asset_exif_and_protection(&tx, asset_id)?;
        let mut protected_fields = Vec::new();

        if legacy_protected {
            let legacy_exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM metadata_overrides WHERE asset_id = ?1 AND field = ?2 AND origin = 'legacy')",
                params![asset_id, field.as_str()],
                |r| r.get(0),
            )?;
            if !legacy_exists {
                // Always snapshot the pre-edit migrated value (even when the user sets the
                // same value or explicit NULL) so a later re-extraction + clear_user_override
                // still restores the protected legacy value until clear_legacy_protection.
                let old_val = old_effective.get_field(field);
                let legacy_json = old_val.validate_and_to_json(field, &row_label)?;
                tx.execute(
                    "INSERT OR IGNORE INTO metadata_overrides (asset_id, field, origin, value_json, updated_at)
                     VALUES (?1, ?2, 'legacy', ?3, ?4)",
                    params![asset_id, field.as_str(), legacy_json, now],
                )?;
                protected_fields.push(field.as_str().to_string());
            }
        }

        tx.execute(
            "INSERT INTO metadata_overrides (asset_id, field, origin, value_json, updated_at)
             VALUES (?1, ?2, 'user', ?3, ?4)
             ON CONFLICT(asset_id, field, origin) DO UPDATE SET
                 value_json = excluded.value_json,
                 updated_at = excluded.updated_at",
            params![asset_id, field.as_str(), value_json, now],
        )?;

        let (chosen_content_id, mut more_protected, offset_conflict) =
            recompute_asset_metadata_in_tx(&tx, asset_id, true)?;
        protected_fields.append(&mut more_protected);
        let new_gen = bump_catalog_generation(&tx)?;
        tx.commit()?;

        Ok(RecomputeAssetReport {
            asset_id,
            chosen_content_id,
            legacy_fields_protected: protected_fields,
            offset_conflict,
            new_catalog_generation: new_gen,
        })
    }

    /// Remove a user metadata override (`origin = 'user'`) for `field` on `asset_id`.
    ///
    /// Falls back to `legacy` if present, otherwise to `chosen` (without re-protecting the
    /// intentionally cleared field).
    pub fn clear_user_override(
        &self,
        asset_id: i64,
        field: MetadataField,
    ) -> DbResult<RecomputeAssetReport> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let _ = load_asset_exif_and_protection(&tx, asset_id)?;
        tx.execute(
            "DELETE FROM metadata_overrides WHERE asset_id = ?1 AND field = ?2 AND origin = 'user'",
            params![asset_id, field.as_str()],
        )?;
        let (chosen_content_id, legacy_fields_protected, offset_conflict) =
            recompute_asset_metadata_in_tx(&tx, asset_id, false)?;
        let new_gen = bump_catalog_generation(&tx)?;
        tx.commit()?;

        Ok(RecomputeAssetReport {
            asset_id,
            chosen_content_id,
            legacy_fields_protected,
            offset_conflict,
            new_catalog_generation: new_gen,
        })
    }

    /// Explicitly clear migration protection for `asset_id`: atomically sets
    /// `assets.legacy_protected = 0`, deletes all `origin = 'legacy'` rows for this Asset,
    /// recomputes effective values from `user > chosen`, and bumps `catalog_generation`.
    ///
    /// Subsequent re-selections or re-extractions will NOT re-protect this Asset.
    pub fn clear_legacy_protection(&self, asset_id: i64) -> DbResult<RecomputeAssetReport> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let _ = load_asset_exif_and_protection(&tx, asset_id)?;
        tx.execute(
            "UPDATE assets SET legacy_protected = 0 WHERE id = ?1",
            params![asset_id],
        )?;
        tx.execute(
            "DELETE FROM metadata_overrides WHERE asset_id = ?1 AND origin = 'legacy'",
            params![asset_id],
        )?;
        let (chosen_content_id, legacy_fields_protected, offset_conflict) =
            recompute_asset_metadata_in_tx(&tx, asset_id, false)?;
        let new_gen = bump_catalog_generation(&tx)?;
        tx.commit()?;

        Ok(RecomputeAssetReport {
            asset_id,
            chosen_content_id,
            legacy_fields_protected,
            offset_conflict,
            new_catalog_generation: new_gen,
        })
    }
}
