//! D5: Original EXIF (`content_metadata`), deterministic representative selection (`chosen`),
//! user/legacy overrides (`metadata_overrides`), and migration protection (`assets.legacy_protected`).
//!
//! Design contract: `docs/development/schema-v11.md` §代表値と補正 / §D5・D6, `docs/development/benchmarks/b2-exif.md`,
//! and `crates/wing-photovault-db/examples/support/representatives.rs`.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use wing_photovault_core::model::ExtractedMetadata;

use crate::error::{DbError, DbResult};
use crate::v11::assets::bump_v11_catalog_generation;
use crate::v11::time::{
    is_valid_capture_timestamp, now_utc_ns, validate_capture_subsec, validate_offset_minutes,
    TimeFieldLocation,
};
use crate::v11::V11Database;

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

impl V11Database {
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
                now,
            ],
        )?;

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
                let new_gen = bump_v11_catalog_generation(&tx)?;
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
        let new_gen = bump_v11_catalog_generation(&tx)?;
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
        let new_gen = bump_v11_catalog_generation(&tx)?;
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
        let new_gen = bump_v11_catalog_generation(&tx)?;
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
        let new_gen = bump_v11_catalog_generation(&tx)?;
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
mod tests {
    use super::*;
    use crate::v11::assets::CreateAssetInput;

    fn seed_storage(db: &V11Database, id: &str) -> i64 {
        db.conn()
            .execute(
                "INSERT INTO storage_config (id, media_type, tier, created_at, updated_at, retired)
                 VALUES (?1, 'ssd', 'hot', 1000, 1000, 0)",
                params![id],
            )
            .unwrap();
        db.conn().last_insert_rowid()
    }

    fn seed_content_only(
        db: &V11Database,
        hash_hex: &str,
        media_kind: &str,
        format: &str,
    ) -> i64 {
        db.conn()
            .execute(
                "INSERT INTO contents (hash_algo, hash_hex, byte_size, media_kind, format, created_at)
                 VALUES ('blake3', ?1, 4096, ?2, ?3, 1000)",
                params![hash_hex, media_kind, format],
            )
            .unwrap();
        db.conn().last_insert_rowid()
    }

    fn seed_file_with_role(
        db: &V11Database,
        storage_key: i64,
        rel_path: &str,
        content_id: i64,
        asset_id: Option<i64>,
        role: &str,
    ) -> i64 {
        db.conn()
            .execute(
                "INSERT INTO files (
                    storage_key, rel_path, file_name, file_stem, ext, byte_size, mtime_ns,
                    content_id, asset_id, role, presence, created_at, updated_at
                 ) VALUES (?1, ?2, 'f.dat', 'f', '.dat', 4096, 1000, ?3, ?4, ?5, 'present', 1000, 1000)",
                params![storage_key, rel_path, content_id, asset_id, role],
            )
            .unwrap();
        db.conn().last_insert_rowid()
    }

    #[test]
    fn representative_selection_handles_1s_diff_subsec_mismatch_offset_conflict_and_thm_exclusion() {
        let db = V11Database::create_in_memory().unwrap();
        let sk = seed_storage(&db, "hot_1");
        let a = db.create_asset(&CreateAssetInput::default()).unwrap();

        // 1. THM / XMP sidecars are excluded even if they have full metadata.
        let c_thm = seed_content_only(&db, "0001thm", "other", "thm");
        db.assign_content_to_asset(c_thm, a.id).unwrap();
        seed_file_with_role(&db, sk, "IMG_0001.THM", c_thm, Some(a.id), "original");
        let rep = db
            .upsert_content_metadata(
                c_thm,
                &ExtractedMetadata {
                    extractor: "native-thm".into(),
                    captured_at: Some("2026-06-01T12:00:00".into()),
                    camera_model: Some("Canon EOS 20D".into()),
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(rep.chosen_content_id, None);
        assert_eq!(db.get_chosen_content(a.id).unwrap(), None);

        // 2. Original RAW (no subsec, no offset) vs Original JPEG (SAME second, has subsec + offset +09:00):
        //    Stage 1 picks RAW, Stage 2 refines to JPEG because same second & no contradiction!
        let c_raw = seed_content_only(&db, "0002raw", "raw", "cr3");
        let c_jpg = seed_content_only(&db, "0003jpg", "image", "jpg");
        db.assign_content_to_asset(c_raw, a.id).unwrap();
        db.assign_content_to_asset(c_jpg, a.id).unwrap();
        seed_file_with_role(&db, sk, "IMG_0001.CR3", c_raw, Some(a.id), "original");
        seed_file_with_role(&db, sk, "IMG_0001.JPG", c_jpg, Some(a.id), "original");

        db.upsert_content_metadata(
            c_raw,
            &ExtractedMetadata {
                extractor: "native-cr3".into(),
                captured_at: Some("2026-06-01T12:00:00".into()),
                camera_model: Some("Canon EOS R5".into()),
                lens_model: Some("RF24-70mm".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let rep2 = db
            .upsert_content_metadata(
                c_jpg,
                &ExtractedMetadata {
                    extractor: "native".into(),
                    captured_at: Some("2026-06-01T12:00:00".into()),
                    captured_subsec: Some("07".into()),
                    captured_offset_minutes: Some(540),
                    camera_model: Some("Canon EOS R5".into()),
                    lens_model: Some("RF24-70mm".into()),
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(rep2.chosen_content_id, Some(c_jpg));
        assert_eq!(rep2.offset_conflict, None);
        let live = db.resolve_asset_by_id(a.id).unwrap().unwrap().asset;
        assert_eq!(live.captured_subsec.as_deref(), Some("07"));
        assert_eq!(live.captured_offset_minutes, Some(540));

        // 3. 1-second difference: JPEG is 1 second later -> Stage 2 MUST NOT refine to JPEG;
        //    RAW stays representative and does NOT inherit JPEG's offset or subsec!
        let rep3 = db
            .upsert_content_metadata(
                c_jpg,
                &ExtractedMetadata {
                    extractor: "native".into(),
                    captured_at: Some("2026-06-01T12:00:01".into()),
                    captured_subsec: Some("07".into()),
                    captured_offset_minutes: Some(540),
                    camera_model: Some("Canon EOS R5".into()),
                    lens_model: Some("RF24-70mm".into()),
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(rep3.chosen_content_id, Some(c_raw));
        let live3 = db.resolve_asset_by_id(a.id).unwrap().unwrap().asset;
        assert_eq!(live3.captured_at.as_deref(), Some("2026-06-01T12:00:00"));
        assert_eq!(live3.captured_subsec, None);
        assert_eq!(live3.captured_offset_minutes, None);

        // 4. Subsec mismatch on same second + known offset conflict (+09:00 vs -05:00):
        //    RAW has subsec "07" and offset +540; JPEG has subsec "7" (NOT equal to "07"!) and offset -300.
        //    Stage 2 must NOT switch to JPEG, and offset_conflict MUST be reported!
        db.upsert_content_metadata(
            c_raw,
            &ExtractedMetadata {
                extractor: "native-cr3".into(),
                captured_at: Some("2026-06-01T12:00:00".into()),
                captured_subsec: Some("07".into()),
                captured_offset_minutes: Some(540),
                camera_model: Some("Canon EOS R5".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let rep4 = db
            .upsert_content_metadata(
                c_jpg,
                &ExtractedMetadata {
                    extractor: "native".into(),
                    captured_at: Some("2026-06-01T12:00:00".into()),
                    captured_subsec: Some("7".into()),
                    captured_offset_minutes: Some(-300),
                    camera_model: Some("Canon EOS R5".into()),
                    lens_model: Some("RF24-70mm".into()),
                    camera_serial: Some("SER1".into()),
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(rep4.chosen_content_id, Some(c_raw));
        let conflict = rep4.offset_conflict.expect("offset conflict must be reported");
        assert_eq!(conflict.asset_id, a.id);
        assert_eq!(conflict.conflicting_offsets, vec![(c_raw, 540), (c_jpg, -300)]);
    }

    #[test]
    fn overrides_distinguish_explicit_null_preserve_raw_json_and_enforce_legacy_protection_lifecycle() {
        let db = V11Database::create_in_memory().unwrap();
        let sk = seed_storage(&db, "hot_1");

        // Simulate a migrated Asset (D11 state): c1 is assigned with matching initial EXIF,
        // chosen = c1, and legacy_protected = 1 (no legacy override rows yet because values match).
        let a = db
            .create_asset(&CreateAssetInput {
                captured_at: Some("2026-05-01T10:00:00".into()),
                camera_model: Some("Migrated Camera".into()),
                lens_model: Some("Migrated Lens".into()),
                ..Default::default()
            })
            .unwrap();
        let c1 = seed_content_only(&db, "aabb1111", "raw", "cr3");
        db.assign_content_to_asset(c1, a.id).unwrap();
        seed_file_with_role(&db, sk, "IMG_1.CR3", c1, Some(a.id), "original");
        db.upsert_content_metadata(
            c1,
            &ExtractedMetadata {
                extractor: "native-cr3".into(),
                captured_at: Some("2026-05-01T10:00:00".into()),
                camera_model: Some("Migrated Camera".into()),
                lens_model: Some("Migrated Lens".into()),
                ..Default::default()
            },
        )
        .unwrap();
        db.conn()
            .execute(
                "UPDATE assets SET legacy_protected = 1 WHERE id = ?1",
                params![a.id],
            )
            .unwrap();
        assert!(db.list_metadata_overrides(a.id).unwrap().is_empty());

        // 1. Re-extraction with different lens_model: because legacy_protected=1,
        //    old effective lens_model ("Migrated Lens") is snapshotted into origin='legacy'
        //    and effective value stays "Migrated Lens"!
        let rep1 = db
            .upsert_content_metadata(
                c1,
                &ExtractedMetadata {
                    extractor: "exiftool".into(),
                    captured_at: Some("2026-05-01T10:00:00".into()),
                    camera_model: Some("Migrated Camera".into()),
                    lens_model: Some("Extracted Lens V1".into()),
                    raw_json: Some(r#"{"LensModel":"Extracted Lens V1"}"#.into()),
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
        assert!(rep1.legacy_fields_protected.contains(&"lens_model".to_string()));
        let live1 = db.resolve_asset_by_id(a.id).unwrap().unwrap().asset;
        assert_eq!(live1.lens_model.as_deref(), Some("Migrated Lens"));

        // 2. Second re-extraction with yet another lens_model MUST NOT overwrite the existing legacy row!
        db.upsert_content_metadata(
            c1,
            &ExtractedMetadata {
                extractor: "exiftool".into(),
                captured_at: Some("2026-05-01T10:00:00".into()),
                camera_model: Some("Migrated Camera".into()),
                lens_model: Some("Extracted Lens V2".into()),
                raw_json: Some(r#"{"LensModel":"Extracted Lens V2"}"#.into()),
                ..Default::default()
            },
        )
        .unwrap();
        let live2 = db.resolve_asset_by_id(a.id).unwrap().unwrap().asset;
        assert_eq!(live2.lens_model.as_deref(), Some("Migrated Lens"));

        // 3. User override on camera_model (which previously matched chosen and had no legacy row yet):
        //    snapshots "Migrated Camera" to legacy BEFORE writing user override (explicit NULL!).
        //    raw_json on content_metadata MUST remain untouched!
        db.set_user_override(a.id, MetadataField::CameraModel, &MetadataValue::Text(None))
            .unwrap();
        let live3 = db.resolve_asset_by_id(a.id).unwrap().unwrap().asset;
        assert_eq!(live3.camera_model, None, "explicit NULL user override must clear camera_model");
        let raw_json: Option<String> = db
            .conn()
            .query_row(
                "SELECT raw_json FROM content_metadata WHERE content_id = ?1",
                [c1],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(raw_json.as_deref(), Some(r#"{"LensModel":"Extracted Lens V2"}"#));

        // 4. Clearing user override on camera_model reverts to legacy ("Migrated Camera")!
        db.clear_user_override(a.id, MetadataField::CameraModel)
            .unwrap();
        let live4 = db.resolve_asset_by_id(a.id).unwrap().unwrap().asset;
        assert_eq!(live4.camera_model.as_deref(), Some("Migrated Camera"));

        // 5. Explicit clear_legacy_protection removes legacy_protected=0 AND all legacy rows together,
        //    recomputing from user > chosen ("Extracted Lens V2").
        db.clear_legacy_protection(a.id).unwrap();
        let live5 = db.resolve_asset_by_id(a.id).unwrap().unwrap().asset;
        assert!(!live5.legacy_protected);
        assert_eq!(live5.lens_model.as_deref(), Some("Extracted Lens V2"));
        assert!(db.list_metadata_overrides(a.id).unwrap().is_empty());

        // 6. Re-protection prevention: a subsequent re-extraction changes lens_model directly
        //    and MUST NOT create any new legacy override rows!
        let rep6 = db
            .upsert_content_metadata(
                c1,
                &ExtractedMetadata {
                    extractor: "exiftool".into(),
                    captured_at: Some("2026-05-01T10:00:00".into()),
                    camera_model: Some("New Camera".into()),
                    lens_model: Some("Extracted Lens V3".into()),
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
        assert!(rep6.legacy_fields_protected.is_empty());
        assert!(db.list_metadata_overrides(a.id).unwrap().is_empty());
        let live6 = db.resolve_asset_by_id(a.id).unwrap().unwrap().asset;
        assert_eq!(live6.lens_model.as_deref(), Some("Extracted Lens V3"));
        assert_eq!(live6.camera_model.as_deref(), Some("New Camera"));
    }

    #[test]
    fn representative_disappearance_and_only_affected_asset_recomputed_with_strict_field_validation() {
        let db = V11Database::create_in_memory().unwrap();
        let sk = seed_storage(&db, "hot_1");
        let a1 = db.create_asset(&CreateAssetInput::default()).unwrap();
        let a2 = db.create_asset(&CreateAssetInput::default()).unwrap();

        let c1 = seed_content_only(&db, "cc1111", "raw", "cr3");
        let c2 = seed_content_only(&db, "cc2222", "raw", "cr3");
        db.assign_content_to_asset(c1, a1.id).unwrap();
        db.assign_content_to_asset(c2, a2.id).unwrap();
        seed_file_with_role(&db, sk, "A1.CR3", c1, Some(a1.id), "original");
        seed_file_with_role(&db, sk, "A2.CR3", c2, Some(a2.id), "original");

        db.upsert_content_metadata(
            c1,
            &ExtractedMetadata {
                extractor: "native-cr3".into(),
                camera_model: Some("Cam A1".into()),
                ..Default::default()
            },
        )
        .unwrap();
        db.upsert_content_metadata(
            c2,
            &ExtractedMetadata {
                extractor: "native-cr3".into(),
                camera_model: Some("Cam A2".into()),
                ..Default::default()
            },
        )
        .unwrap();

        let a2_updated_before = db.resolve_asset_by_id(a2.id).unwrap().unwrap().asset.updated_at;

        // Add user override on a1.lens_model, then unlink c1 (representative disappears!).
        db.set_user_override(
            a1.id,
            MetadataField::LensModel,
            &MetadataValue::Text(Some("User Kept Lens".into())),
        )
        .unwrap();
        db.unlink_content_all_copies(c1).unwrap();

        // a1 has no chosen, camera_model becomes NULL, but user override lens_model is preserved!
        assert_eq!(db.get_chosen_content(a1.id).unwrap(), None);
        let a1_after = db.resolve_asset_by_id(a1.id).unwrap().unwrap().asset;
        assert_eq!(a1_after.camera_model, None);
        assert_eq!(a1_after.lens_model.as_deref(), Some("User Kept Lens"));

        // Unaffected asset a2 was NOT touched!
        let a2_after = db.resolve_asset_by_id(a2.id).unwrap().unwrap().asset;
        assert_eq!(a2_after.updated_at, a2_updated_before);
        assert_eq!(a2_after.camera_model.as_deref(), Some("Cam A2"));

        // Unknown field name & invalid override types MUST be rejected.
        assert!(MetadataField::parse("rating").is_err());
        assert!(db
            .set_user_override(a1.id, MetadataField::Iso, &MetadataValue::Text(Some("400".into())))
            .is_err());
        assert!(db
            .set_user_override(a1.id, MetadataField::GpsLat, &MetadataValue::Real(Some(f64::INFINITY)))
            .is_err());
        assert!(db
            .set_user_override(
                a1.id,
                MetadataField::Capture,
                &MetadataValue::Capture(CaptureOverrideValue {
                    captured_at: Some("2026-06-01T12:00:00".into()),
                    captured_subsec: Some("1234567890".into()),
                    captured_offset_minutes: None,
                }),
            )
            .is_err());
    }

    #[test]
    fn review_item1_same_value_and_null_user_override_preserve_legacy_protection_until_explicit_clear() {
        let db = V11Database::create_in_memory().unwrap();
        let sk = seed_storage(&db, "hot_1");

        // Migrated Asset: camera_model = Some("A"), lens_model = None, legacy_protected = 1, no legacy rows yet.
        let a = db
            .create_asset(&CreateAssetInput {
                camera_model: Some("A".into()),
                lens_model: None,
                ..Default::default()
            })
            .unwrap();
        let c1 = seed_content_only(&db, "leg1111", "raw", "cr3");
        db.assign_content_to_asset(c1, a.id).unwrap();
        seed_file_with_role(&db, sk, "IMG_L1.CR3", c1, Some(a.id), "original");
        db.upsert_content_metadata(
            c1,
            &ExtractedMetadata {
                extractor: "native-cr3".into(),
                camera_model: Some("A".into()),
                lens_model: None,
                ..Default::default()
            },
        )
        .unwrap();
        db.conn()
            .execute(
                "UPDATE assets SET legacy_protected = 1 WHERE id = ?1",
                params![a.id],
            )
            .unwrap();

        // 1. User sets SAME non-null value ("A") on camera_model AND SAME explicit NULL on lens_model.
        db.set_user_override(
            a.id,
            MetadataField::CameraModel,
            &MetadataValue::Text(Some("A".into())),
        )
        .unwrap();
        db.set_user_override(a.id, MetadataField::LensModel, &MetadataValue::Text(None))
            .unwrap();

        // 2. Original EXIF is re-extracted with different values ("B" and "Lens B").
        db.upsert_content_metadata(
            c1,
            &ExtractedMetadata {
                extractor: "exiftool".into(),
                camera_model: Some("B".into()),
                lens_model: Some("Lens B".into()),
                ..Default::default()
            },
        )
        .unwrap();

        // 3. Clearing user overrides MUST fall back to protected legacy values ("A" and NULL), NOT "B"!
        db.clear_user_override(a.id, MetadataField::CameraModel)
            .unwrap();
        db.clear_user_override(a.id, MetadataField::LensModel)
            .unwrap();
        let after_clear_user = db.resolve_asset_by_id(a.id).unwrap().unwrap().asset;
        assert_eq!(after_clear_user.camera_model.as_deref(), Some("A"));
        assert_eq!(after_clear_user.lens_model, None);
        assert!(after_clear_user.legacy_protected);

        // 4. Only after explicit clear_legacy_protection do values switch to "B" / "Lens B".
        db.clear_legacy_protection(a.id).unwrap();
        let after_clear_legacy = db.resolve_asset_by_id(a.id).unwrap().unwrap().asset;
        assert!(!after_clear_legacy.legacy_protected);
        assert_eq!(after_clear_legacy.camera_model.as_deref(), Some("B"));
        assert_eq!(after_clear_legacy.lens_model.as_deref(), Some("Lens B"));
    }

    #[test]
    fn review_item3_membership_changes_report_offset_conflicts_without_extra_recompute() {
        let db = V11Database::create_in_memory().unwrap();
        let sk = seed_storage(&db, "hot_1");
        let a1 = db.create_asset(&CreateAssetInput::default()).unwrap();
        let a2 = db.create_asset(&CreateAssetInput::default()).unwrap();

        // Seed metadata on unassigned contents FIRST (offsets +540 and 0 on same second).
        let c1 = seed_content_only(&db, "off1111", "raw", "cr3");
        let c2 = seed_content_only(&db, "off2222", "image", "jpg");
        let c3 = seed_content_only(&db, "off3333", "image", "jpg");
        for (cid, off) in [(c1, 540), (c2, 0), (c3, -300)] {
            assert!(db
                .upsert_content_metadata(
                    cid,
                    &ExtractedMetadata {
                        extractor: "native".into(),
                        captured_at: Some("2026-06-01T12:00:00".into()),
                        captured_offset_minutes: Some(off),
                        ..Default::default()
                    },
                )
                .unwrap()
                .is_none());
        }

        // 1. assign_content_to_asset: 1st has no conflict, 2nd reports conflict directly (no extra recompute!).
        let r1 = db.assign_content_to_asset(c1, a1.id).unwrap();
        assert!(r1.offset_conflicts.is_empty());
        let r2 = db.assign_content_to_asset(c2, a1.id).unwrap();
        assert_eq!(
            r2.offset_conflicts,
            vec![OffsetConflict {
                asset_id: a1.id,
                conflicting_offsets: vec![(c1, 540), (c2, 0)],
            }]
        );
        let gen_after_r2 = r2.new_catalog_generation;
        assert_eq!(db.catalog_generation().unwrap(), gen_after_r2);

        // 2. bind_file_to_asset on an undetermined file of c3 -> a1 directly reports 3-way conflict!
        let f3 = seed_file_with_role(&db, sk, "IMG_3.JPG", c3, None, "original");
        let bind_conflict = db.bind_file_to_asset(f3, a1.id).unwrap();
        assert_eq!(
            bind_conflict,
            Some(OffsetConflict {
                asset_id: a1.id,
                conflicting_offsets: vec![(c1, 540), (c2, 0), (c3, -300)],
            })
        );

        // 3. unlink_content_all_copies(c3) still reports remaining 2-way conflict on a1!
        let unlinked = db.unlink_content_all_copies(c3).unwrap();
        assert_eq!(
            unlinked.offset_conflicts,
            vec![OffsetConflict {
                asset_id: a1.id,
                conflicting_offsets: vec![(c1, 540), (c2, 0)],
            }]
        );

        // 4. Moving c2 -> a2 resolves a1's conflict; merging a1 -> a2 directly reports the conflict on a2!
        let moved = db.assign_content_to_asset(c2, a2.id).unwrap();
        assert!(moved.offset_conflicts.is_empty());
        let merged = db.merge_assets(a1.id, a2.id).unwrap();
        assert_eq!(
            merged.offset_conflicts,
            vec![OffsetConflict {
                asset_id: a2.id,
                conflicting_offsets: vec![(c1, 540), (c2, 0)],
            }]
        );
    }
}
