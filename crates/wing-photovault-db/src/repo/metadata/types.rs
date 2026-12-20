use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{DbError, DbResult};
use crate::repo::time::{validate_capture_subsec, validate_offset_minutes, TimeFieldLocation};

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
pub(super) struct ExifSnapshot {
    pub(super) captured_at: Option<String>,
    pub(super) captured_subsec: Option<String>,
    pub(super) captured_offset_minutes: Option<i32>,
    pub(super) camera_make: Option<String>,
    pub(super) camera_model: Option<String>,
    pub(super) camera_serial: Option<String>,
    pub(super) lens_model_raw: Option<String>,
    pub(super) lens_model: Option<String>,
    pub(super) focal_length_mm: Option<f64>,
    pub(super) focal_length_35mm: Option<f64>,
    pub(super) f_number: Option<f64>,
    pub(super) shutter_speed_s: Option<f64>,
    pub(super) shutter_speed_str: Option<String>,
    pub(super) iso: Option<i64>,
    pub(super) exposure_bias: Option<f64>,
    pub(super) width: Option<i64>,
    pub(super) height: Option<i64>,
    pub(super) orientation: Option<i64>,
    pub(super) gps_lat: Option<f64>,
    pub(super) gps_lon: Option<f64>,
    pub(super) duration_ms: Option<i64>,
    pub(super) fps: Option<f64>,
}

impl ExifSnapshot {
    pub(super) fn get_field(&self, field: MetadataField) -> MetadataValue {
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

    pub(super) fn set_field(&mut self, field: MetadataField, val: MetadataValue) {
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
