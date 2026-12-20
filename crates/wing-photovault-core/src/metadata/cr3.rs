use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::Path;

use exif::{In, Value};

use crate::model::{CaptureTimeOrigin, ExtractedMetadata};

use super::native::{
    format_shutter, normalize_exif_datetime, parse_exif_offset_minutes_strict, populate_from_exif,
    value_as_ascii,
};

/// Canon CR3 metadata UUID inside `moov` box: 85c0b687-820f-11e0-8111-f4ce462b6a48
pub(super) const CANON_CR3_UUID: [u8; 16] = [
    0x85, 0xc0, 0xb6, 0x87, 0x82, 0x0f, 0x11, 0xe0, 0x81, 0x11, 0xf4, 0xce, 0x46, 0x2b, 0x6a, 0x48,
];

/// Hard upper bound on ISOBMFF box iterations to guard against malformed/malicious CR3 inputs.
const MAX_BOX_ITERATIONS: usize = 1024;

/// Lightweight ISOBMFF box walker for Canon CR3: skips image data (`mdat`) and reads only `moov` -> Canon `uuid` -> `CMT1`/`CMT2`.
pub(super) fn extract_cr3_native(path: &Path) -> Option<ExtractedMetadata> {
    let mut file = File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();

    let (moov_start, moov_end) = find_box(&mut file, 0, file_len, b"moov")?;
    let mut cursor = moov_start;
    let mut uuid_payload_range = None;
    let mut iter_count = 0usize;

    while cursor + 8 <= moov_end && iter_count < MAX_BOX_ITERATIONS {
        iter_count += 1;
        let (box_type, payload_start, box_end) = read_box_header(&mut file, cursor, moov_end)?;
        if &box_type == b"uuid" && box_end - payload_start >= 16 {
            file.seek(SeekFrom::Start(payload_start)).ok()?;
            let mut uuid = [0u8; 16];
            file.read_exact(&mut uuid).ok()?;
            if uuid == CANON_CR3_UUID {
                uuid_payload_range = Some((payload_start + 16, box_end));
                break;
            }
        }
        if box_end <= cursor {
            break;
        }
        cursor = box_end;
    }

    let (cmt_start, cmt_end) = uuid_payload_range?;
    let mut meta = ExtractedMetadata {
        extractor: "native-cr3".to_string(),
        ..Default::default()
    };
    let mut parsed_any = false;

    let mut pos = cmt_start;
    let mut cmt_iters = 0usize;
    while pos + 8 <= cmt_end && cmt_iters < MAX_BOX_ITERATIONS {
        cmt_iters += 1;
        let (box_type, payload_start, box_end) = read_box_header(&mut file, pos, cmt_end)?;
        if &box_type == b"CMT1" || &box_type == b"CMT2" || &box_type == b"CMT4" {
            let size = (box_end - payload_start) as usize;
            if size > 0 && size <= 4 * 1024 * 1024 {
                file.seek(SeekFrom::Start(payload_start)).ok()?;
                let mut raw = vec![0u8; size];
                if file.read_exact(&mut raw).is_ok() {
                    let mut cur = Cursor::new(raw);
                    if let Ok(exif) = exif::Reader::new().read_from_container(&mut cur) {
                        if &box_type == b"CMT2" {
                            populate_from_cr3_cmt2(&exif, &mut meta);
                        } else {
                            populate_from_exif(&exif, &mut meta);
                        }
                        parsed_any = true;
                    }
                }
            }
        }
        if box_end <= pos {
            break;
        }
        pos = box_end;
    }

    if parsed_any {
        Some(meta)
    } else {
        None
    }
}

fn find_box(file: &mut File, start: u64, end: u64, target: &[u8; 4]) -> Option<(u64, u64)> {
    let mut pos = start;
    let mut iters = 0usize;
    while pos + 8 <= end && iters < MAX_BOX_ITERATIONS {
        iters += 1;
        let (box_type, payload_start, box_end) = read_box_header(file, pos, end)?;
        if &box_type == target {
            return Some((payload_start, box_end));
        }
        if box_end <= pos {
            break;
        }
        pos = box_end;
    }
    None
}

fn read_box_header(file: &mut File, pos: u64, limit: u64) -> Option<([u8; 4], u64, u64)> {
    file.seek(SeekFrom::Start(pos)).ok()?;
    let mut hdr = [0u8; 8];
    file.read_exact(&mut hdr).ok()?;
    let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
    let box_type = [hdr[4], hdr[5], hdr[6], hdr[7]];

    let (payload_start, box_end) = if size32 == 1 {
        let mut ext = [0u8; 8];
        file.read_exact(&mut ext).ok()?;
        let size64 = u64::from_be_bytes(ext);
        (pos + 16, pos.saturating_add(size64).min(limit))
    } else if size32 == 0 {
        (pos + 8, limit)
    } else if size32 >= 8 {
        (pos + 8, pos.saturating_add(size32).min(limit))
    } else {
        return None;
    };

    if payload_start > box_end {
        return None;
    }
    Some((box_type, payload_start, box_end))
}

/// Canon CR3 stores ExifIFD tags directly in IFD0 of the `CMT2` TIFF box (without an ExifIFD pointer),
/// so `kamadak-exif` tags them with `Context::Tiff`. Match by raw EXIF tag number here.
///
/// Pairs each timestamp tag strictly with its matching subsecond and offset tag:
/// - `0x9003` (`DateTimeOriginal`) <-> `0x9291` (`SubSecTimeOriginal`) + `0x9011` (`OffsetTimeOriginal`)
/// - `0x9004` (`DateTimeDigitized`) <-> `0x9292` (`SubSecTimeDigitized`) + `0x9012` (`OffsetTimeDigitized`)
///
/// Never borrows `OffsetTimeOriginal` for a fallback `DateTimeDigitized` or `CMT1 DateTime`.
pub(super) fn populate_from_cr3_cmt2(exif: &exif::Exif, meta: &mut ExtractedMetadata) {
    let mut dt_orig: Option<String> = None;
    let mut subsec_orig: Option<String> = None;
    let mut offset_orig: Option<i32> = None;

    let mut dt_dig: Option<String> = None;
    let mut subsec_dig: Option<String> = None;
    let mut offset_dig: Option<i32> = None;

    for field in exif.fields() {
        if field.ifd_num != In::PRIMARY {
            continue;
        }
        match field.tag.number() {
            0x9003 => {
                if let Some(dt) = value_as_ascii(&field.value) {
                    dt_orig = Some(normalize_exif_datetime(&dt));
                }
            }
            0x9004 => {
                if let Some(dt) = value_as_ascii(&field.value) {
                    dt_dig = Some(normalize_exif_datetime(&dt));
                }
            }
            0x9011 => {
                if let Some(off) = value_as_ascii(&field.value) {
                    offset_orig = parse_exif_offset_minutes_strict(&off);
                }
            }
            0x9012 => {
                if let Some(off) = value_as_ascii(&field.value) {
                    offset_dig = parse_exif_offset_minutes_strict(&off);
                }
            }
            0x9291 => {
                if let Some(s) = value_as_ascii(&field.value) {
                    subsec_orig = Some(s);
                }
            }
            0x9292 => {
                if let Some(s) = value_as_ascii(&field.value) {
                    subsec_dig = Some(s);
                }
            }
            0x829A => {
                if let Value::Rational(v) = &field.value {
                    if let Some(r) = v.first() {
                        if r.denom != 0 {
                            meta.shutter_speed_s = Some(r.num as f64 / r.denom as f64);
                            meta.shutter_speed_str = Some(format_shutter(r.num, r.denom));
                        }
                    }
                }
            }
            0x829D => {
                if let Value::Rational(v) = &field.value {
                    if let Some(r) = v.first() {
                        if r.denom != 0 {
                            meta.f_number = Some(r.num as f64 / r.denom as f64);
                        }
                    }
                }
            }
            0x8827 => {
                if let Some(iso) = field.value.get_uint(0) {
                    meta.iso = Some(iso as i64);
                }
            }
            0x9204 => {
                if let Value::SRational(v) = &field.value {
                    if let Some(r) = v.first() {
                        if r.denom != 0 {
                            meta.exposure_bias = Some(r.num as f64 / r.denom as f64);
                        }
                    }
                }
            }
            0x920A => {
                if let Value::Rational(v) = &field.value {
                    if let Some(r) = v.first() {
                        if r.denom != 0 {
                            meta.focal_length_mm = Some(r.num as f64 / r.denom as f64);
                        }
                    }
                }
            }
            0xA002 => {
                if let Some(w) = field.value.get_uint(0) {
                    meta.width = Some(w as i64);
                }
            }
            0xA003 => {
                if let Some(h) = field.value.get_uint(0) {
                    meta.height = Some(h as i64);
                }
            }
            0xA405 => {
                if let Some(fl35) = field.value.get_uint(0) {
                    meta.focal_length_35mm = Some(fl35 as f64);
                }
            }
            0xA431 => {
                if let Some(serial) = value_as_ascii(&field.value) {
                    meta.camera_serial = Some(serial);
                }
            }
            0xA434 => {
                if let Some(lens) = value_as_ascii(&field.value) {
                    meta.lens_model_raw = Some(lens);
                }
            }
            _ => {}
        }
    }

    if let Some(dt) = dt_orig {
        // DateTimeOriginal takes precedence over CMT1 DateTime; always replace the whole tuple
        // so a stale CMT1 offset/subsec is never attached to DateTimeOriginal.
        meta.captured_at = Some(dt);
        meta.captured_subsec = subsec_orig;
        meta.captured_offset_minutes = offset_orig;
        meta.capture_time_origin = Some(CaptureTimeOrigin::Original);
    } else if meta.captured_at.is_none() {
        if let Some(dt) = dt_dig {
            meta.captured_at = Some(dt);
            meta.captured_subsec = subsec_dig;
            meta.captured_offset_minutes = offset_dig;
            meta.capture_time_origin = Some(CaptureTimeOrigin::Digitized);
        }
    }
}
