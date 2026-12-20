//! D5: Original EXIF (`content_metadata`), deterministic representative selection (`chosen`),
//! user/legacy overrides (`metadata_overrides`), and migration protection (`assets.legacy_protected`).
//!
//! Design contract: `docs/development/schema-v11.md` §代表値と補正 / §D5・D6 and `docs/development/benchmarks/b2-exif.md`.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use wing_photovault_core::model::ExtractedMetadata;

use crate::error::{DbError, DbResult};
use crate::repo::assets::bump_catalog_generation;
use crate::repo::time::{
    is_valid_capture_timestamp, now_utc_ns, validate_capture_subsec, validate_offset_minutes,
    TimeFieldLocation,
};
use crate::Database;

/// Allowlisted `metadata_overrides.field` values (`docs/development/schema-v11.md` §代表値と補正).
///
/// Limited strictly to `capture` (the 3-key capture timestamp tuple) plus the 19 EXIF
/// columns of `assets`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum MetadataField {
    Capture,
    CameraMake,
    CameraModel,
    CameraSerial,
    LensModelRaw,
    LensModel,
    FocalLengthMm,
    FocalLength35mm,
    FNumber,
    ShutterSpeedS,
    ShutterSpeedStr,
    Iso,
    ExposureBias,
    Width,
    Height,
    Orientation,
    GpsLat,
    GpsLon,
    DurationMs,
    Fps,
}

impl MetadataField {
    pub const ALL: [MetadataField; 20] = [
        MetadataField::Capture,
        MetadataField::CameraMake,
        MetadataField::CameraModel,
        MetadataField::CameraSerial,
        MetadataField::LensModelRaw,
        MetadataField::LensModel,
        MetadataField::FocalLengthMm,
        MetadataField::FocalLength35mm,
        MetadataField::FNumber,
        MetadataField::ShutterSpeedS,
        MetadataField::ShutterSpeedStr,
        MetadataField::Iso,
        MetadataField::ExposureBias,
        MetadataField::Width,
        MetadataField::Height,
        MetadataField::Orientation,
        MetadataField::GpsLat,
        MetadataField::GpsLon,
        MetadataField::DurationMs,
        MetadataField::Fps,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Capture => "capture",
            Self::CameraMake => "camera_make",
            Self::CameraModel => "camera_model",
            Self::CameraSerial => "camera_serial",
            Self::LensModelRaw => "lens_model_raw",
            Self::LensModel => "lens_model",
            Self::FocalLengthMm => "focal_length_mm",
            Self::FocalLength35mm => "focal_length_35mm",
            Self::FNumber => "f_number",
            Self::ShutterSpeedS => "shutter_speed_s",
            Self::ShutterSpeedStr => "shutter_speed_str",
            Self::Iso => "iso",
            Self::ExposureBias => "exposure_bias",
            Self::Width => "width",
            Self::Height => "height",
            Self::Orientation => "orientation",
            Self::GpsLat => "gps_lat",
            Self::GpsLon => "gps_lon",
            Self::DurationMs => "duration_ms",
            Self::Fps => "fps",
        }
    }

    pub fn parse(raw: &str) -> DbResult<Self> {
        match raw {
            "capture" => Ok(Self::Capture),
            "camera_make" => Ok(Self::CameraMake),
            "camera_model" => Ok(Self::CameraModel),
            "camera_serial" => Ok(Self::CameraSerial),
            "lens_model_raw" => Ok(Self::LensModelRaw),
            "lens_model" => Ok(Self::LensModel),
            "focal_length_mm" => Ok(Self::FocalLengthMm),
            "focal_length_35mm" => Ok(Self::FocalLength35mm),
            "f_number" => Ok(Self::FNumber),
            "shutter_speed_s" => Ok(Self::ShutterSpeedS),
            "shutter_speed_str" => Ok(Self::ShutterSpeedStr),
            "iso" => Ok(Self::Iso),
            "exposure_bias" => Ok(Self::ExposureBias),
            "width" => Ok(Self::Width),
            "height" => Ok(Self::Height),
            "orientation" => Ok(Self::Orientation),
            "gps_lat" => Ok(Self::GpsLat),
            "gps_lon" => Ok(Self::GpsLon),
            "duration_ms" => Ok(Self::DurationMs),
            "fps" => Ok(Self::Fps),
            other => Err(DbError::InvalidInput(format!(
                "unsupported metadata_overrides.field '{other}'"
            ))),
        }
    }
}

/// Cohesive 3-key capture timestamp tuple stored under `metadata_overrides.field = 'capture'`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CaptureOverrideValue {
    pub captured_at: Option<String>,
    pub captured_subsec: Option<String>,
    pub captured_offset_minutes: Option<i32>,
}

/// Typed value for a single `metadata_overrides` entry.
///
/// Explicit `None` inside a variant serializes as JSON `null` (distinct from having no override row).
#[derive(Debug, Clone, PartialEq)]
pub enum MetadataValue {
    Capture(CaptureOverrideValue),
    Text(Option<String>),
    Real(Option<f64>),
    Integer(Option<i64>),
}

impl MetadataValue {
    /// Validate that `self` matches `field`'s column type and D3b / finite-float rules,
    /// then serialize to canonical JSON for `metadata_overrides.value_json`.
    pub fn validate_and_to_json(&self, field: MetadataField, row_label: &str) -> DbResult<String> {
        match (field, self) {
            (MetadataField::Capture, MetadataValue::Capture(cap)) => {
                validate_capture_subsec(
                    cap.captured_subsec.as_deref(),
                    &TimeFieldLocation::new("metadata_overrides", "captured_subsec", row_label),
                )?;
                if let Some(off) = cap.captured_offset_minutes {
                    validate_offset_minutes(
                        off,
                        Some(&TimeFieldLocation::new(
                            "metadata_overrides",
                            "captured_offset_minutes",
                            row_label,
                        )),
                    )?;
                }
                let mut obj = Map::new();
                obj.insert(
                    "captured_at".to_string(),
                    cap.captured_at
                        .clone()
                        .map(Value::String)
                        .unwrap_or(Value::Null),
                );
                obj.insert(
                    "captured_subsec".to_string(),
                    cap.captured_subsec
                        .clone()
                        .map(Value::String)
                        .unwrap_or(Value::Null),
                );
                obj.insert(
                    "captured_offset_minutes".to_string(),
                    cap.captured_offset_minutes
                        .map(|v| Value::Number(v.into()))
                        .unwrap_or(Value::Null),
                );
                serde_json::to_string(&Value::Object(obj)).map_err(|e| {
                    DbError::InvalidInput(format!("failed to serialize capture override: {e}"))
                })
            }
            (
                MetadataField::CameraMake
                | MetadataField::CameraModel
                | MetadataField::CameraSerial
                | MetadataField::LensModelRaw
                | MetadataField::LensModel
                | MetadataField::ShutterSpeedStr,
                MetadataValue::Text(v),
            ) => serde_json::to_string(v).map_err(|e| {
                DbError::InvalidInput(format!("failed to serialize text override: {e}"))
            }),
            (
                MetadataField::FocalLengthMm
                | MetadataField::FocalLength35mm
                | MetadataField::FNumber
                | MetadataField::ShutterSpeedS
                | MetadataField::ExposureBias
                | MetadataField::GpsLat
                | MetadataField::GpsLon
                | MetadataField::Fps,
                MetadataValue::Real(v),
            ) => {
                if let Some(f) = v {
                    if !f.is_finite() {
                        return Err(DbError::InvalidInput(format!(
                            "non-finite REAL value ({f}) for metadata_overrides.{}",
                            field.as_str()
                        )));
                    }
                }
                serde_json::to_string(v).map_err(|e| {
                    DbError::InvalidInput(format!("failed to serialize real override: {e}"))
                })
            }
            (
                MetadataField::Iso
                | MetadataField::Width
                | MetadataField::Height
                | MetadataField::Orientation
                | MetadataField::DurationMs,
                MetadataValue::Integer(v),
            ) => serde_json::to_string(v).map_err(|e| {
                DbError::InvalidInput(format!("failed to serialize integer override: {e}"))
            }),
            _ => Err(DbError::InvalidInput(format!(
                "metadata value type mismatch for field '{}'",
                field.as_str()
            ))),
        }
    }

    pub fn from_json_str(field: MetadataField, raw_json: &str, row_label: &str) -> DbResult<Self> {
        let v: Value = serde_json::from_str(raw_json).map_err(|e| {
            DbError::InvalidInput(format!(
                "invalid JSON in metadata_overrides.{} ({row_label}): {e}",
                field.as_str()
            ))
        })?;
        match field {
            MetadataField::Capture => {
                let obj = v.as_object().ok_or_else(|| {
                    DbError::InvalidInput(format!(
                        "metadata_overrides.capture ({row_label}) must be a 3-key JSON object"
                    ))
                })?;
                if obj.len() != 3
                    || !obj.contains_key("captured_at")
                    || !obj.contains_key("captured_subsec")
                    || !obj.contains_key("captured_offset_minutes")
                {
                    return Err(DbError::InvalidInput(format!(
                        "metadata_overrides.capture ({row_label}) must contain exactly captured_at, captured_subsec, captured_offset_minutes"
                    )));
                }
                let captured_at = match &obj["captured_at"] {
                    Value::Null => None,
                    Value::String(s) => Some(s.clone()),
                    _ => {
                        return Err(DbError::InvalidInput(format!(
                            "metadata_overrides.capture.captured_at ({row_label}) must be string or null"
                        )));
                    }
                };
                let captured_subsec = match &obj["captured_subsec"] {
                    Value::Null => None,
                    Value::String(s) => Some(s.clone()),
                    _ => {
                        return Err(DbError::InvalidInput(format!(
                            "metadata_overrides.capture.captured_subsec ({row_label}) must be string or null"
                        )));
                    }
                };
                let captured_offset_minutes = match &obj["captured_offset_minutes"] {
                    Value::Null => None,
                    Value::Number(n) => {
                        let i = n.as_i64().ok_or_else(|| {
                            DbError::InvalidInput(format!(
                                "metadata_overrides.capture.captured_offset_minutes ({row_label}) must be integer"
                            ))
                        })?;
                        let i32_val = i32::try_from(i).map_err(|_| {
                            DbError::InvalidInput(format!(
                                "metadata_overrides.capture.captured_offset_minutes ({row_label}) out of range: {i}"
                            ))
                        })?;
                        validate_offset_minutes(
                            i32_val,
                            Some(&TimeFieldLocation::new(
                                "metadata_overrides",
                                "captured_offset_minutes",
                                row_label,
                            )),
                        )?;
                        Some(i32_val)
                    }
                    _ => {
                        return Err(DbError::InvalidInput(format!(
                            "metadata_overrides.capture.captured_offset_minutes ({row_label}) must be integer or null"
                        )));
                    }
                };
                Ok(MetadataValue::Capture(CaptureOverrideValue {
                    captured_at,
                    captured_subsec,
                    captured_offset_minutes,
                }))
            }
            MetadataField::CameraMake
            | MetadataField::CameraModel
            | MetadataField::CameraSerial
            | MetadataField::LensModelRaw
            | MetadataField::LensModel
            | MetadataField::ShutterSpeedStr => match v {
                Value::Null => Ok(MetadataValue::Text(None)),
                Value::String(s) => Ok(MetadataValue::Text(Some(s))),
                _ => Err(DbError::InvalidInput(format!(
                    "metadata_overrides.{} ({row_label}) must be string or null",
                    field.as_str()
                ))),
            },
            MetadataField::FocalLengthMm
            | MetadataField::FocalLength35mm
            | MetadataField::FNumber
            | MetadataField::ShutterSpeedS
            | MetadataField::ExposureBias
            | MetadataField::GpsLat
            | MetadataField::GpsLon
            | MetadataField::Fps => match v {
                Value::Null => Ok(MetadataValue::Real(None)),
                Value::Number(n) => {
                    let f = n.as_f64().ok_or_else(|| {
                        DbError::InvalidInput(format!(
                            "metadata_overrides.{} ({row_label}) must be finite number",
                            field.as_str()
                        ))
                    })?;
                    if !f.is_finite() {
                        return Err(DbError::InvalidInput(format!(
                            "metadata_overrides.{} ({row_label}) must be finite number",
                            field.as_str()
                        )));
                    }
                    Ok(MetadataValue::Real(Some(f)))
                }
                _ => Err(DbError::InvalidInput(format!(
                    "metadata_overrides.{} ({row_label}) must be number or null",
                    field.as_str()
                ))),
            },
            MetadataField::Iso
            | MetadataField::Width
            | MetadataField::Height
            | MetadataField::Orientation
            | MetadataField::DurationMs => match v {
                Value::Null => Ok(MetadataValue::Integer(None)),
                Value::Number(n) => {
                    let i = n.as_i64().ok_or_else(|| {
                        DbError::InvalidInput(format!(
                            "metadata_overrides.{} ({row_label}) must be integer",
                            field.as_str()
                        ))
                    })?;
                    Ok(MetadataValue::Integer(Some(i)))
                }
                _ => Err(DbError::InvalidInput(format!(
                    "metadata_overrides.{} ({row_label}) must be integer or null",
                    field.as_str()
                ))),
            },
        }
    }
}

/// Row from `metadata_overrides`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MetadataOverrideRow {
    pub asset_id: i64,
    pub field: String,
    pub origin: String,
    pub value_json: String,
    pub updated_at: i64,
}

/// Reported when eligible contents of an Asset carry conflicting known `captured_offset_minutes`.
///
/// The system never guesses or fills a missing offset from a sibling; conflicting known offsets
/// are reported explicitly for review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OffsetConflict {
    pub asset_id: i64,
    /// Sorted `(content_id, captured_offset_minutes)` pairs with distinct known offsets.
    pub conflicting_offsets: Vec<(i64, i32)>,
}

/// Summary of recomputing representative (`chosen`) and effective EXIF search columns for one Asset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecomputeAssetReport {
    pub asset_id: i64,
    pub chosen_content_id: Option<i64>,
    pub legacy_fields_protected: Vec<String>,
    pub offset_conflict: Option<OffsetConflict>,
    pub new_catalog_generation: i64,
}

/// Effective EXIF column snapshot for an `assets` row (or a `content_metadata` row).
#[derive(Debug, Clone, Default, PartialEq)]
struct ExifSnapshot {
    captured_at: Option<String>,
    captured_subsec: Option<String>,
    captured_offset_minutes: Option<i32>,
    camera_make: Option<String>,
    camera_model: Option<String>,
    camera_serial: Option<String>,
    lens_model_raw: Option<String>,
    lens_model: Option<String>,
    focal_length_mm: Option<f64>,
    focal_length_35mm: Option<f64>,
    f_number: Option<f64>,
    shutter_speed_s: Option<f64>,
    shutter_speed_str: Option<String>,
    iso: Option<i64>,
    exposure_bias: Option<f64>,
    width: Option<i64>,
    height: Option<i64>,
    orientation: Option<i64>,
    gps_lat: Option<f64>,
    gps_lon: Option<f64>,
    duration_ms: Option<i64>,
    fps: Option<f64>,
}

impl ExifSnapshot {
    fn get_field(&self, field: MetadataField) -> MetadataValue {
        match field {
            MetadataField::Capture => MetadataValue::Capture(CaptureOverrideValue {
                captured_at: self.captured_at.clone(),
                captured_subsec: self.captured_subsec.clone(),
                captured_offset_minutes: self.captured_offset_minutes,
            }),
            MetadataField::CameraMake => MetadataValue::Text(self.camera_make.clone()),
            MetadataField::CameraModel => MetadataValue::Text(self.camera_model.clone()),
            MetadataField::CameraSerial => MetadataValue::Text(self.camera_serial.clone()),
            MetadataField::LensModelRaw => MetadataValue::Text(self.lens_model_raw.clone()),
            MetadataField::LensModel => MetadataValue::Text(self.lens_model.clone()),
            MetadataField::FocalLengthMm => MetadataValue::Real(self.focal_length_mm),
            MetadataField::FocalLength35mm => MetadataValue::Real(self.focal_length_35mm),
            MetadataField::FNumber => MetadataValue::Real(self.f_number),
            MetadataField::ShutterSpeedS => MetadataValue::Real(self.shutter_speed_s),
            MetadataField::ShutterSpeedStr => MetadataValue::Text(self.shutter_speed_str.clone()),
            MetadataField::Iso => MetadataValue::Integer(self.iso),
            MetadataField::ExposureBias => MetadataValue::Real(self.exposure_bias),
            MetadataField::Width => MetadataValue::Integer(self.width),
            MetadataField::Height => MetadataValue::Integer(self.height),
            MetadataField::Orientation => MetadataValue::Integer(self.orientation),
            MetadataField::GpsLat => MetadataValue::Real(self.gps_lat),
            MetadataField::GpsLon => MetadataValue::Real(self.gps_lon),
            MetadataField::DurationMs => MetadataValue::Integer(self.duration_ms),
            MetadataField::Fps => MetadataValue::Real(self.fps),
        }
    }

    fn set_field(&mut self, field: MetadataField, val: MetadataValue) {
        match (field, val) {
            (MetadataField::Capture, MetadataValue::Capture(c)) => {
                self.captured_at = c.captured_at;
                self.captured_subsec = c.captured_subsec;
                self.captured_offset_minutes = c.captured_offset_minutes;
            }
            (MetadataField::CameraMake, MetadataValue::Text(v)) => self.camera_make = v,
            (MetadataField::CameraModel, MetadataValue::Text(v)) => self.camera_model = v,
            (MetadataField::CameraSerial, MetadataValue::Text(v)) => self.camera_serial = v,
            (MetadataField::LensModelRaw, MetadataValue::Text(v)) => self.lens_model_raw = v,
            (MetadataField::LensModel, MetadataValue::Text(v)) => self.lens_model = v,
            (MetadataField::FocalLengthMm, MetadataValue::Real(v)) => self.focal_length_mm = v,
            (MetadataField::FocalLength35mm, MetadataValue::Real(v)) => self.focal_length_35mm = v,
            (MetadataField::FNumber, MetadataValue::Real(v)) => self.f_number = v,
            (MetadataField::ShutterSpeedS, MetadataValue::Real(v)) => self.shutter_speed_s = v,
            (MetadataField::ShutterSpeedStr, MetadataValue::Text(v)) => self.shutter_speed_str = v,
            (MetadataField::Iso, MetadataValue::Integer(v)) => self.iso = v,
            (MetadataField::ExposureBias, MetadataValue::Real(v)) => self.exposure_bias = v,
            (MetadataField::Width, MetadataValue::Integer(v)) => self.width = v,
            (MetadataField::Height, MetadataValue::Integer(v)) => self.height = v,
            (MetadataField::Orientation, MetadataValue::Integer(v)) => self.orientation = v,
            (MetadataField::GpsLat, MetadataValue::Real(v)) => self.gps_lat = v,
            (MetadataField::GpsLon, MetadataValue::Real(v)) => self.gps_lon = v,
            (MetadataField::DurationMs, MetadataValue::Integer(v)) => self.duration_ms = v,
            (MetadataField::Fps, MetadataValue::Real(v)) => self.fps = v,
            _ => unreachable!("MetadataValue variant already validated against MetadataField"),
        }
    }
}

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

fn load_asset_exif_and_protection(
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

fn load_overrides_typed(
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

/// Write validated metadata. The caller owns validation, asset recomputation and commit.
pub(super) fn upsert_content_metadata_in_tx(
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

#[cfg(test)]
mod tests;
