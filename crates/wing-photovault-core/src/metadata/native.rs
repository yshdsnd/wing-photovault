use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use exif::{In, Tag, Value};

use crate::model::{CaptureTimeOrigin, ExtractedMetadata};

use super::cr3::extract_cr3_native;

/// Fast Rust-native EXIF extraction for JPEG, CR2/TIFF, Canon CR3 (ISOBMFF CMT1/CMT2),
/// and Canon CRW via companion `.THM` (standard JPEG EXIF sidecar).
/// Accepts extensions with or without a leading dot and in any ASCII case (e.g. `".cr3"` or `"CR3"`).
pub fn extract_native(path: &Path, ext: &str) -> Option<ExtractedMetadata> {
    let normalized = ext.trim_start_matches('.').to_ascii_lowercase();
    match normalized.as_str() {
        "cr3" => extract_cr3_native(path),
        "crw" => extract_crw_companion_thm(path),
        "jpg" | "jpeg" | "cr2" | "tif" | "tiff" | "dng" | "nef" | "arw" => {
            extract_container_native(path)
        }
        _ => None,
    }
}

/// Old Canon CRW cameras write a companion `.THM` file that is a standard EXIF JPEG.
fn extract_crw_companion_thm(crw_path: &Path) -> Option<ExtractedMetadata> {
    for ext_candidate in ["THM", "thm"] {
        let thm_path = crw_path.with_extension(ext_candidate);
        if thm_path.is_file() {
            if let Some(mut meta) = extract_container_native(&thm_path) {
                meta.extractor = "native-thm".to_string();
                return Some(meta);
            }
        }
    }
    None
}

fn extract_container_native(path: &Path) -> Option<ExtractedMetadata> {
    let file = File::open(path).ok()?;
    let mut bufreader = BufReader::new(file);
    let exif = exif::Reader::new().read_from_container(&mut bufreader).ok()?;
    let mut meta = ExtractedMetadata {
        extractor: "native".to_string(),
        ..Default::default()
    };
    populate_from_exif(&exif, &mut meta);
    Some(meta)
}

/// Parse a strict EXIF timezone offset string (`±HH:MM`, `00 <= HH <= 23`, `00 <= MM <= 59`)
/// into signed minutes (`-1439..=1439`).
///
/// - `"+00:00"` -> `Some(0)` (explicit UTC; distinct from `None` unknown).
/// - `"-00:00"` -> `None` (ISO-8601 / RFC 3339 convention for unknown local offset).
/// - Never guesses or falls back to local system timezone; rejects blank placeholders (`"   :  "`),
///   `"Z"`, `"+0900"`, out-of-range hours/minutes, and non-ASCII digits.
pub fn parse_exif_offset_minutes_strict(raw: &str) -> Option<i32> {
    let b = raw.as_bytes();
    if b.len() != 6 || b[3] != b':' {
        return None;
    }
    let sign = match b[0] {
        b'+' => 1i32,
        b'-' => -1i32,
        _ => return None,
    };
    if ![1, 2, 4, 5].iter().all(|&i| b[i].is_ascii_digit()) {
        return None;
    }
    let hours = i32::from((b[1] - b'0') * 10 + (b[2] - b'0'));
    let mins = i32::from((b[4] - b'0') * 10 + (b[5] - b'0'));
    if hours > 23 || mins >= 60 {
        return None;
    }
    if sign < 0 && hours == 0 && mins == 0 {
        return None;
    }
    Some(sign * (hours * 60 + mins))
}

pub(super) fn value_as_ascii(value: &Value) -> Option<String> {
    match value {
        Value::Ascii(items) => items
            .first()
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .map(|s| s.trim_matches('\0').trim().to_string())
            .filter(|s| !s.is_empty()),
        _ => None,
    }
}

pub(super) fn populate_from_exif(exif: &exif::Exif, meta: &mut ExtractedMetadata) {
    if meta.captured_at.is_none() {
        if let Some(dt) = get_ascii(exif, Tag::DateTimeOriginal) {
            meta.captured_at = Some(normalize_exif_datetime(&dt));
            meta.captured_subsec = get_ascii(exif, Tag::SubSecTimeOriginal);
            meta.captured_offset_minutes = get_ascii(exif, Tag::OffsetTimeOriginal)
                .and_then(|s| parse_exif_offset_minutes_strict(&s));
            meta.capture_time_origin = Some(CaptureTimeOrigin::Original);
        } else if let Some(dt) = get_ascii(exif, Tag::DateTimeDigitized) {
            meta.captured_at = Some(normalize_exif_datetime(&dt));
            meta.captured_subsec = get_ascii(exif, Tag::SubSecTimeDigitized);
            meta.captured_offset_minutes = get_ascii(exif, Tag::OffsetTimeDigitized)
                .and_then(|s| parse_exif_offset_minutes_strict(&s));
            meta.capture_time_origin = Some(CaptureTimeOrigin::Digitized);
        } else if let Some(dt) = get_ascii(exif, Tag::DateTime) {
            meta.captured_at = Some(normalize_exif_datetime(&dt));
            meta.captured_subsec = get_ascii(exif, Tag::SubSecTime);
            meta.captured_offset_minutes = get_ascii(exif, Tag::OffsetTime)
                .and_then(|s| parse_exif_offset_minutes_strict(&s));
            meta.capture_time_origin = Some(CaptureTimeOrigin::ModifyDate);
        }
    }
    if meta.camera_make.is_none() {
        meta.camera_make = get_ascii(exif, Tag::Make);
    }
    if meta.camera_model.is_none() {
        meta.camera_model = get_ascii(exif, Tag::Model);
    }
    if meta.camera_serial.is_none() {
        meta.camera_serial = get_ascii(exif, Tag::BodySerialNumber);
    }
    if meta.lens_model_raw.is_none() {
        meta.lens_model_raw = get_ascii(exif, Tag::LensModel);
    }
    if meta.focal_length_mm.is_none() {
        meta.focal_length_mm = get_rational(exif, Tag::FocalLength);
    }
    if meta.focal_length_35mm.is_none() {
        meta.focal_length_35mm = get_u32(exif, Tag::FocalLengthIn35mmFilm).map(|v| v as f64);
    }
    if meta.f_number.is_none() {
        meta.f_number = get_rational(exif, Tag::FNumber);
    }
    if meta.shutter_speed_s.is_none() {
        if let Some((num, den)) = get_rational_pair(exif, Tag::ExposureTime) {
            if den != 0 {
                meta.shutter_speed_s = Some(num as f64 / den as f64);
                meta.shutter_speed_str = Some(format_shutter(num, den));
            }
        }
    }
    if meta.iso.is_none() {
        meta.iso = get_u32(exif, Tag::PhotographicSensitivity).map(|v| v as i64);
    }
    if meta.exposure_bias.is_none() {
        meta.exposure_bias = get_srational(exif, Tag::ExposureBiasValue);
    }
    if meta.width.is_none() {
        meta.width = get_u32(exif, Tag::PixelXDimension)
            .or_else(|| get_u32(exif, Tag::ImageWidth))
            .map(|v| v as i64);
    }
    if meta.height.is_none() {
        meta.height = get_u32(exif, Tag::PixelYDimension)
            .or_else(|| get_u32(exif, Tag::ImageLength))
            .map(|v| v as i64);
    }
    if meta.orientation.is_none() {
        meta.orientation = get_u32(exif, Tag::Orientation).map(|v| v as i64);
    }
}

fn get_ascii(exif: &exif::Exif, tag: Tag) -> Option<String> {
    let field = exif.get_field(tag, In::PRIMARY)?;
    match &field.value {
        Value::Ascii(items) => items
            .first()
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .map(|s| s.trim_matches('\0').trim().to_string())
            .filter(|s| !s.is_empty()),
        _ => Some(field.display_value().to_string().trim().to_string()).filter(|s| !s.is_empty()),
    }
}

fn get_u32(exif: &exif::Exif, tag: Tag) -> Option<u32> {
    let field = exif.get_field(tag, In::PRIMARY)?;
    field.value.get_uint(0)
}

fn get_rational(exif: &exif::Exif, tag: Tag) -> Option<f64> {
    let (n, d) = get_rational_pair(exif, tag)?;
    if d == 0 {
        None
    } else {
        Some(n as f64 / d as f64)
    }
}

fn get_rational_pair(exif: &exif::Exif, tag: Tag) -> Option<(u32, u32)> {
    let field = exif.get_field(tag, In::PRIMARY)?;
    match &field.value {
        Value::Rational(v) => v.first().map(|r| (r.num, r.denom)),
        _ => None,
    }
}

fn get_srational(exif: &exif::Exif, tag: Tag) -> Option<f64> {
    let field = exif.get_field(tag, In::PRIMARY)?;
    match &field.value {
        Value::SRational(v) => v.first().and_then(|r| {
            if r.denom == 0 {
                None
            } else {
                Some(r.num as f64 / r.denom as f64)
            }
        }),
        _ => None,
    }
}

pub(super) fn format_shutter(num: u32, den: u32) -> String {
    if num == 0 || den == 0 {
        return "0".to_string();
    }
    if num >= den {
        let secs = num as f64 / den as f64;
        if (secs - secs.round()).abs() < 1e-6 {
            format!("{}s", secs.round() as u64)
        } else {
            format!("{secs:.1}s")
        }
    } else {
        let inv = (den as f64 / num as f64).round() as u64;
        format!("1/{inv}")
    }
}

pub(super) fn normalize_exif_datetime(raw: &str) -> String {
    // Convert "YYYY:MM:DD HH:MM:SS" -> "YYYY-MM-DDTHH:MM:SS"
    let trimmed = raw.trim();
    if trimmed.len() >= 19 && &trimmed[4..5] == ":" && &trimmed[7..8] == ":" {
        format!(
            "{}-{}-{}T{}",
            &trimmed[0..4],
            &trimmed[5..7],
            &trimmed[8..10],
            &trimmed[11..19]
        )
    } else {
        trimmed.to_string()
    }
}
