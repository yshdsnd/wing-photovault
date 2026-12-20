use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use wing_photovault_core::model::ExtractedMetadata;

use super::representative::recompute_asset_metadata_in_tx;
use super::types::RecomputeAssetReport;
use crate::error::{DbError, DbResult};
use crate::repo::assets::bump_catalog_generation;
use crate::repo::time::{
    now_utc_ns, validate_capture_subsec, validate_offset_minutes, TimeFieldLocation,
};
use crate::Database;

pub(crate) fn validate_extracted_metadata(
    content_id: i64,
    meta: &ExtractedMetadata,
) -> DbResult<()> {
    let row_label = format!("content#{content_id}");
    if meta.extractor.trim().is_empty() {
        return Err(DbError::InvalidInput(format!(
            "content_metadata.extractor must be non-empty ({row_label})"
        )));
    }
    validate_capture_subsec(
        meta.captured_subsec.as_deref(),
        &TimeFieldLocation::new("content_metadata", "captured_subsec", &row_label),
    )?;
    if let Some(off) = meta.captured_offset_minutes {
        validate_offset_minutes(
            off,
            Some(&TimeFieldLocation::new(
                "content_metadata",
                "captured_offset_minutes",
                &row_label,
            )),
        )?;
    }
    for (col, val) in [
        ("focal_length_mm", meta.focal_length_mm),
        ("focal_length_35mm", meta.focal_length_35mm),
        ("f_number", meta.f_number),
        ("shutter_speed_s", meta.shutter_speed_s),
        ("exposure_bias", meta.exposure_bias),
        ("gps_lat", meta.gps_lat),
        ("gps_lon", meta.gps_lon),
        ("fps", meta.fps),
    ] {
        if let Some(f) = val {
            if !f.is_finite() {
                return Err(DbError::InvalidInput(format!(
                    "non-finite REAL value ({f}) in content_metadata.{col} ({row_label})"
                )));
            }
        }
    }
    Ok(())
}

/// Write validated metadata. The caller owns validation, asset recomputation and commit.
pub(in crate::repo) fn upsert_content_metadata_in_tx(
    tx: &Transaction<'_>,
    content_id: i64,
    meta: &ExtractedMetadata,
    now_ns: i64,
) -> DbResult<()> {
    tx.execute(
        "INSERT INTO content_metadata (
            content_id, extractor, captured_at, captured_subsec, captured_offset_minutes,
            camera_make, camera_model, camera_serial, lens_model_raw, lens_model,
            focal_length_mm, focal_length_35mm, f_number, shutter_speed_s, shutter_speed_str,
            iso, exposure_bias, width, height, orientation, gps_lat, gps_lon,
            duration_ms, fps, raw_json, extracted_at
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5,
            ?6, ?7, ?8, ?9, ?10,
            ?11, ?12, ?13, ?14, ?15,
            ?16, ?17, ?18, ?19, ?20, ?21, ?22,
            ?23, ?24, ?25, ?26
         )
         ON CONFLICT(content_id) DO UPDATE SET
            extractor = excluded.extractor,
            captured_at = excluded.captured_at,
            captured_subsec = excluded.captured_subsec,
            captured_offset_minutes = excluded.captured_offset_minutes,
            camera_make = excluded.camera_make,
            camera_model = excluded.camera_model,
            camera_serial = excluded.camera_serial,
            lens_model_raw = excluded.lens_model_raw,
            lens_model = excluded.lens_model,
            focal_length_mm = excluded.focal_length_mm,
            focal_length_35mm = excluded.focal_length_35mm,
            f_number = excluded.f_number,
            shutter_speed_s = excluded.shutter_speed_s,
            shutter_speed_str = excluded.shutter_speed_str,
            iso = excluded.iso,
            exposure_bias = excluded.exposure_bias,
            width = excluded.width,
            height = excluded.height,
            orientation = excluded.orientation,
            gps_lat = excluded.gps_lat,
            gps_lon = excluded.gps_lon,
            duration_ms = excluded.duration_ms,
            fps = excluded.fps,
            raw_json = COALESCE(excluded.raw_json, content_metadata.raw_json),
            extracted_at = excluded.extracted_at",
        params![
            content_id,
            meta.extractor,
            meta.captured_at,
            meta.captured_subsec,
            meta.captured_offset_minutes,
            meta.camera_make,
            meta.camera_model,
            meta.camera_serial,
            meta.lens_model_raw,
            meta.lens_model,
            meta.focal_length_mm,
            meta.focal_length_35mm,
            meta.f_number,
            meta.shutter_speed_s,
            meta.shutter_speed_str,
            meta.iso,
            meta.exposure_bias,
            meta.width,
            meta.height,
            meta.orientation,
            meta.gps_lat,
            meta.gps_lon,
            meta.duration_ms,
            meta.fps,
            meta.raw_json,
            now_ns,
        ],
    )?;
    Ok(())
}

impl Database {
    /// Insert or re-extract `content_metadata` for `content_id` (preserving `raw_json`),
    /// then recompute ONLY the single Asset owning `content_id` (if assigned) and bump
    /// `catalog_generation` in the same transaction.
    pub fn upsert_content_metadata(
        &self,
        content_id: i64,
        meta: &ExtractedMetadata,
    ) -> DbResult<Option<RecomputeAssetReport>> {
        validate_extracted_metadata(content_id, meta)?;
        let now = now_utc_ns()?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let content_exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM contents WHERE id = ?1)",
            params![content_id],
            |r| r.get(0),
        )?;
        if !content_exists {
            return Err(DbError::InvalidInput(format!(
                "unknown content #{content_id}"
            )));
        }

        upsert_content_metadata_in_tx(&tx, content_id, meta, now)?;

        let owner_asset: Option<i64> = tx
            .query_row(
                "SELECT asset_id FROM asset_contents WHERE content_id = ?1",
                params![content_id],
                |r| r.get(0),
            )
            .optional()?;

        let report = match owner_asset {
            Some(asset_id) => {
                let (chosen_content_id, legacy_fields_protected, offset_conflict) =
                    recompute_asset_metadata_in_tx(&tx, asset_id, true)?;
                let new_gen = bump_catalog_generation(&tx)?;
                Some(RecomputeAssetReport {
                    asset_id,
                    chosen_content_id,
                    legacy_fields_protected,
                    offset_conflict,
                    new_catalog_generation: new_gen,
                })
            }
            None => None,
        };

        tx.commit()?;
        Ok(report)
    }
}
