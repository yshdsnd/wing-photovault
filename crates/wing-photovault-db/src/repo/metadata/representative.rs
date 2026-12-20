use std::cmp::Ordering;
use std::collections::BTreeSet;

use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};

use super::overrides::load_overrides_typed;
use super::types::{ExifSnapshot, MetadataField, OffsetConflict, RecomputeAssetReport};
use crate::error::{DbError, DbResult};
use crate::repo::assets::bump_catalog_generation;
use crate::repo::time::{is_valid_capture_timestamp, now_utc_ns};
use crate::Database;

#[derive(Debug, Clone)]
struct CandidateRow {
    content_id: i64,
    is_derivative: bool,
    is_raw: bool,
    hash_algo: String,
    hash_hex: String,
    dated: bool,
    completeness: u8,
    exif: ExifSnapshot,
}

pub(super) fn load_asset_exif_and_protection(
    tx: &Transaction<'_>,
    asset_id: i64,
) -> DbResult<(bool, ExifSnapshot)> {
    let row = tx
        .query_row(
            "SELECT legacy_protected,
                    captured_at, captured_subsec, captured_offset_minutes,
                    camera_make, camera_model, camera_serial, lens_model_raw, lens_model,
                    focal_length_mm, focal_length_35mm, f_number, shutter_speed_s, shutter_speed_str,
                    iso, exposure_bias, width, height, orientation, gps_lat, gps_lon, duration_ms, fps
             FROM assets WHERE id = ?1",
            params![asset_id],
            |r| {
                let legacy_protected = r.get::<_, i64>(0)? != 0;
                let snap = ExifSnapshot {
                    captured_at: r.get(1)?,
                    captured_subsec: r.get(2)?,
                    captured_offset_minutes: r.get(3)?,
                    camera_make: r.get(4)?,
                    camera_model: r.get(5)?,
                    camera_serial: r.get(6)?,
                    lens_model_raw: r.get(7)?,
                    lens_model: r.get(8)?,
                    focal_length_mm: r.get(9)?,
                    focal_length_35mm: r.get(10)?,
                    f_number: r.get(11)?,
                    shutter_speed_s: r.get(12)?,
                    shutter_speed_str: r.get(13)?,
                    iso: r.get(14)?,
                    exposure_bias: r.get(15)?,
                    width: r.get(16)?,
                    height: r.get(17)?,
                    orientation: r.get(18)?,
                    gps_lat: r.get(19)?,
                    gps_lon: r.get(20)?,
                    duration_ms: r.get(21)?,
                    fps: r.get(22)?,
                };
                Ok((legacy_protected, snap))
            },
        )
        .optional()?;
    row.ok_or_else(|| DbError::InvalidInput(format!("unknown live asset #{asset_id}")))
}

fn load_candidates_for_asset(tx: &Transaction<'_>, asset_id: i64) -> DbResult<Vec<CandidateRow>> {
    let mut stmt = tx.prepare(
        "WITH source_roles AS (
             SELECT f.content_id, f.role
             FROM files f
             WHERE f.content_id IN (SELECT content_id FROM asset_contents WHERE asset_id = ?1)
             UNION ALL
             SELECT r.content_id, r.restore_role AS role
             FROM retained r
             WHERE r.content_id IN (SELECT content_id FROM asset_contents WHERE asset_id = ?1)
         ), roles AS (
             SELECT content_id,
                    MAX(role = 'original') AS has_original,
                    MAX(role = 'exported') AS has_exported
             FROM source_roles
             GROUP BY content_id
         )
         SELECT ac.content_id,
                (COALESCE(ro.has_exported, 0) AND NOT COALESCE(ro.has_original, 0)) AS is_derivative,
                (c.media_kind = 'raw') AS is_raw,
                c.hash_algo,
                c.hash_hex,
                m.captured_at, m.captured_subsec, m.captured_offset_minutes,
                m.camera_make, m.camera_model, m.camera_serial, m.lens_model_raw, m.lens_model,
                m.focal_length_mm, m.focal_length_35mm, m.f_number, m.shutter_speed_s, m.shutter_speed_str,
                m.iso, m.exposure_bias, m.width, m.height, m.orientation, m.gps_lat, m.gps_lon, m.duration_ms, m.fps
         FROM asset_contents ac
         JOIN contents c ON c.id = ac.content_id
         JOIN content_metadata m ON m.content_id = ac.content_id
         LEFT JOIN roles ro ON ro.content_id = ac.content_id
         WHERE ac.asset_id = ?1
           AND c.media_kind IN ('raw', 'image', 'video')
           AND lower(c.format) NOT IN ('thm', 'xmp')",
    )?;

    let mut out = Vec::new();
    let mut rows = stmt.query(params![asset_id])?;
    while let Some(r) = rows.next()? {
        let exif = ExifSnapshot {
            captured_at: r.get(5)?,
            captured_subsec: r.get(6)?,
            captured_offset_minutes: r.get(7)?,
            camera_make: r.get(8)?,
            camera_model: r.get(9)?,
            camera_serial: r.get(10)?,
            lens_model_raw: r.get(11)?,
            lens_model: r.get(12)?,
            focal_length_mm: r.get(13)?,
            focal_length_35mm: r.get(14)?,
            f_number: r.get(15)?,
            shutter_speed_s: r.get(16)?,
            shutter_speed_str: r.get(17)?,
            iso: r.get(18)?,
            exposure_bias: r.get(19)?,
            width: r.get(20)?,
            height: r.get(21)?,
            orientation: r.get(22)?,
            gps_lat: r.get(23)?,
            gps_lon: r.get(24)?,
            duration_ms: r.get(25)?,
            fps: r.get(26)?,
        };
        let dated = exif
            .captured_at
            .as_deref()
            .is_some_and(is_valid_capture_timestamp);
        let completeness = u8::from(exif.camera_model.is_some())
            + u8::from(exif.lens_model.is_some())
            + u8::from(exif.camera_serial.is_some())
            + u8::from(exif.captured_subsec.is_some());
        out.push(CandidateRow {
            content_id: r.get(0)?,
            is_derivative: r.get::<_, i64>(1)? != 0,
            is_raw: r.get::<_, i64>(2)? != 0,
            hash_algo: r.get(3)?,
            hash_hex: r.get(4)?,
            dated,
            completeness,
            exif,
        });
    }
    Ok(out)
}

fn select_representative(candidates: &[CandidateRow]) -> Option<&CandidateRow> {
    if candidates.is_empty() {
        return None;
    }

    // Stage 1 (B2 base): original before derivative, valid capture date, RAW, completeness,
    // hash_algo, hash_hex, content_id.
    let base = candidates
        .iter()
        .min_by(|a, b| {
            a.is_derivative
                .cmp(&b.is_derivative)
                .then_with(|| b.dated.cmp(&a.dated))
                .then_with(|| b.is_raw.cmp(&a.is_raw))
                .then_with(|| b.completeness.cmp(&a.completeness))
                .then_with(|| a.hash_algo.cmp(&b.hash_algo))
                .then_with(|| a.hash_hex.cmp(&b.hash_hex))
                .then_with(|| a.content_id.cmp(&b.content_id))
        })?;

    if base.is_derivative || !base.dated {
        return Some(base);
    }

    // Stage 2 (B2 refinement): re-rank original candidates with the EXACT same captured_at second
    // that do not contradict base's known subsec/camera_model/camera_serial/lens_model.
    let refined = candidates
        .iter()
        .filter(|c| {
            !c.is_derivative
                && c.dated
                && c.exif.captured_at == base.exif.captured_at
                && (base.exif.captured_subsec.is_none()
                    || c.exif.captured_subsec == base.exif.captured_subsec)
                && (base.exif.camera_model.is_none()
                    || c.exif.camera_model == base.exif.camera_model)
                && (base.exif.camera_serial.is_none()
                    || c.exif.camera_serial == base.exif.camera_serial)
                && (base.exif.lens_model.is_none() || c.exif.lens_model == base.exif.lens_model)
        })
        .min_by(|a, b| {
            b.exif
                .captured_subsec
                .is_some()
                .cmp(&a.exif.captured_subsec.is_some())
                .then_with(|| {
                    b.exif
                        .captured_offset_minutes
                        .is_some()
                        .cmp(&a.exif.captured_offset_minutes.is_some())
                })
                .then_with(|| b.completeness.cmp(&a.completeness))
                .then_with(|| b.is_raw.cmp(&a.is_raw))
                .then_with(|| a.hash_algo.cmp(&b.hash_algo))
                .then_with(|| a.hash_hex.cmp(&b.hash_hex))
                .then_with(|| a.content_id.cmp(&b.content_id))
                .then_with(|| Ordering::Equal)
        });

    refined.or(Some(base))
}

fn detect_offset_conflict(asset_id: i64, candidates: &[CandidateRow]) -> Option<OffsetConflict> {
    let mut distinct: BTreeSet<i32> = BTreeSet::new();
    let mut pairs: Vec<(i64, i32)> = Vec::new();
    for c in candidates {
        if let Some(off) = c.exif.captured_offset_minutes {
            distinct.insert(off);
            pairs.push((c.content_id, off));
        }
    }
    if distinct.len() >= 2 {
        pairs.sort_unstable();
        Some(OffsetConflict {
            asset_id,
            conflicting_offsets: pairs,
        })
    } else {
        None
    }
}

fn write_asset_exif_snapshot(
    tx: &Transaction<'_>,
    asset_id: i64,
    snap: &ExifSnapshot,
    now_ns: i64,
) -> DbResult<()> {
    tx.execute(
        "UPDATE assets SET
            captured_at = ?2,
            captured_subsec = ?3,
            captured_offset_minutes = ?4,
            camera_make = ?5,
            camera_model = ?6,
            camera_serial = ?7,
            lens_model_raw = ?8,
            lens_model = ?9,
            focal_length_mm = ?10,
            focal_length_35mm = ?11,
            f_number = ?12,
            shutter_speed_s = ?13,
            shutter_speed_str = ?14,
            iso = ?15,
            exposure_bias = ?16,
            width = ?17,
            height = ?18,
            orientation = ?19,
            gps_lat = ?20,
            gps_lon = ?21,
            duration_ms = ?22,
            fps = ?23,
            updated_at = ?24
         WHERE id = ?1",
        params![
            asset_id,
            snap.captured_at,
            snap.captured_subsec,
            snap.captured_offset_minutes,
            snap.camera_make,
            snap.camera_model,
            snap.camera_serial,
            snap.lens_model_raw,
            snap.lens_model,
            snap.focal_length_mm,
            snap.focal_length_35mm,
            snap.f_number,
            snap.shutter_speed_s,
            snap.shutter_speed_str,
            snap.iso,
            snap.exposure_bias,
            snap.width,
            snap.height,
            snap.orientation,
            snap.gps_lat,
            snap.gps_lon,
            snap.duration_ms,
            snap.fps,
            now_ns,
        ],
    )?;
    Ok(())
}

/// Core single-Asset recomputation inside an active transaction (does NOT bump `catalog_generation`
/// itself so callers like D4 membership operations can recompute 1 or 2 affected Assets and bump
/// `catalog_generation` once per transaction).
///
/// When `protect_legacy_on_change` is `true` and `assets.legacy_protected == 1`, any field whose
/// effective value would change for the first time (neither `user` nor `legacy` override exists)
/// is snapshotted into `metadata_overrides (origin = 'legacy')` BEFORE updating `assets`, without
/// ever overwriting an existing `legacy` row.
pub(crate) fn recompute_asset_metadata_in_tx(
    tx: &Transaction<'_>,
    asset_id: i64,
    protect_legacy_on_change: bool,
) -> DbResult<(Option<i64>, Vec<String>, Option<OffsetConflict>)> {
    let (legacy_protected, old_effective) = load_asset_exif_and_protection(tx, asset_id)?;
    let candidates = load_candidates_for_asset(tx, asset_id)?;
    let offset_conflict = detect_offset_conflict(asset_id, &candidates);
    let winner = select_representative(&candidates);

    let chosen_content_id = match winner {
        Some(w) => {
            tx.execute(
                "INSERT INTO chosen (asset_id, content_id) VALUES (?1, ?2)
                 ON CONFLICT(asset_id) DO UPDATE SET content_id = excluded.content_id",
                params![asset_id, w.content_id],
            )?;
            Some(w.content_id)
        }
        None => {
            tx.execute("DELETE FROM chosen WHERE asset_id = ?1", params![asset_id])?;
            None
        }
    };

    let chosen_exif = winner.map(|w| w.exif.clone()).unwrap_or_default();
    let (user_overrides, mut legacy_overrides) = load_overrides_typed(tx, asset_id)?;
    let now = now_utc_ns()?;
    let row_label = format!("asset#{asset_id}");

    let mut newly_protected = Vec::new();
    let mut resolved = ExifSnapshot::default();

    for field in MetadataField::ALL {
        let candidate_effective = if let Some(u) = user_overrides.get(&field) {
            u.clone()
        } else if let Some(l) = legacy_overrides.get(&field) {
            l.clone()
        } else {
            chosen_exif.get_field(field)
        };

        let old_val = old_effective.get_field(field);
        if protect_legacy_on_change
            && legacy_protected
            && !user_overrides.contains_key(&field)
            && !legacy_overrides.contains_key(&field)
            && candidate_effective != old_val
        {
            let value_json = old_val.validate_and_to_json(field, &row_label)?;
            tx.execute(
                "INSERT OR IGNORE INTO metadata_overrides (asset_id, field, origin, value_json, updated_at)
                 VALUES (?1, ?2, 'legacy', ?3, ?4)",
                params![asset_id, field.as_str(), value_json, now],
            )?;
            legacy_overrides.insert(field, old_val.clone());
            newly_protected.push(field.as_str().to_string());
            resolved.set_field(field, old_val);
        } else {
            resolved.set_field(field, candidate_effective);
        }
    }

    write_asset_exif_snapshot(tx, asset_id, &resolved, now)?;
    Ok((chosen_content_id, newly_protected, offset_conflict))
}

impl Database {
    /// Re-select representative (`chosen`) and recompute effective search columns for ONE Asset
    /// only, updating `catalog_generation` in the same transaction.
    pub fn recompute_asset_metadata(&self, asset_id: i64) -> DbResult<RecomputeAssetReport> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let (chosen_content_id, legacy_fields_protected, offset_conflict) =
            recompute_asset_metadata_in_tx(&tx, asset_id, true)?;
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

    /// Return the representative `content_id` currently recorded in `chosen` for `asset_id`.
    pub fn get_chosen_content(&self, asset_id: i64) -> DbResult<Option<i64>> {
        self.conn
            .query_row(
                "SELECT content_id FROM chosen WHERE asset_id = ?1",
                params![asset_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into)
    }
}
