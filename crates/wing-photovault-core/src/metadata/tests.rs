use super::*;
use std::collections::HashMap;
use std::io::Cursor;

use crate::model::CaptureTimeOrigin;

#[test]
fn normalizes_exif_datetime_format() {
    assert_eq!(
        normalize_exif_datetime("2026:11:24 14:05:09"),
        "2026-11-24T14:05:09"
    );
}

#[test]
fn formats_shutter_speeds() {
    assert_eq!(format_shutter(1, 2000), "1/2000");
    assert_eq!(format_shutter(2, 1), "2s");
}

#[test]
fn parses_cr3_cmt2_exif_tags_stored_in_ifd0() {
    // Minimal little-endian TIFF (CMT2 layout) with ISO (0x8827) and LensModel (0xA434) in IFD0
    let lens = b"RF200-800mm F6.3-9 IS USM\0";
    let mut tiff = Vec::new();
    tiff.extend_from_slice(b"II"); // Little endian
    tiff.extend_from_slice(&42u16.to_le_bytes());
    tiff.extend_from_slice(&8u32.to_le_bytes()); // IFD0 offset = 8

    let num_entries: u16 = 2;
    tiff.extend_from_slice(&num_entries.to_le_bytes());
    // Value data offset = 8 + 2 + 2*12 + 4 = 38
    let lens_offset: u32 = 38;

    // Entry 1: ISO (0x8827), SHORT (3), count 1, value 2500
    tiff.extend_from_slice(&0x8827u16.to_le_bytes());
    tiff.extend_from_slice(&3u16.to_le_bytes());
    tiff.extend_from_slice(&1u32.to_le_bytes());
    tiff.extend_from_slice(&2500u16.to_le_bytes());
    tiff.extend_from_slice(&0u16.to_le_bytes());

    // Entry 2: LensModel (0xA434), ASCII (2), count lens.len(), offset lens_offset
    tiff.extend_from_slice(&0xA434u16.to_le_bytes());
    tiff.extend_from_slice(&2u16.to_le_bytes());
    tiff.extend_from_slice(&(lens.len() as u32).to_le_bytes());
    tiff.extend_from_slice(&lens_offset.to_le_bytes());

    // Next IFD offset = 0
    tiff.extend_from_slice(&0u32.to_le_bytes());
    assert_eq!(tiff.len(), lens_offset as usize);
    tiff.extend_from_slice(lens);

    let mut cur = Cursor::new(tiff);
    let exif = exif::Reader::new().read_from_container(&mut cur).unwrap();
    let mut meta = ExtractedMetadata {
        extractor: "native-cr3".into(),
        ..Default::default()
    };
    populate_from_cr3_cmt2(&exif, &mut meta);

    assert_eq!(meta.iso, Some(2500));
    assert_eq!(
        meta.lens_model_raw.as_deref(),
        Some("RF200-800mm F6.3-9 IS USM")
    );
}

#[test]
fn parses_exiftool_json_for_legacy_cr2_and_video() {
    let json = br#"[{
            "Make": "Canon",
            "Model": "Canon EOS 20D",
            "DateTimeOriginal": "2005:08:10 10:15:30",
            "LensID": "Canon EF 100-400mm f/4.5-5.6L IS USM",
            "FocalLength": "400.0 mm",
            "FNumber": 5.6,
            "ExposureTime": "1/1000",
            "ISO": 400,
            "Duration": "0:00:12"
        }]"#;
    let meta = parse_exiftool_json(json, "exiftool-stay-open").unwrap();
    assert_eq!(meta.camera_model.as_deref(), Some("Canon EOS 20D"));
    assert_eq!(
        meta.lens_model_raw.as_deref(),
        Some("Canon EF 100-400mm f/4.5-5.6L IS USM")
    );
    assert_eq!(meta.focal_length_mm, Some(400.0));
    assert_eq!(meta.f_number, Some(5.6));
    assert_eq!(meta.shutter_speed_str.as_deref(), Some("1/1000"));
    assert_eq!(meta.iso, Some(400));
    assert_eq!(meta.duration_ms, Some(12_000));
}

#[test]
fn auto_fallback_triggers_for_legacy_cr2_missing_lens_but_not_complete_cr3() {
    let complete_cr3 = ExtractedMetadata {
        captured_at: Some("2026-11-22T11:58:45".into()),
        camera_model: Some("Canon EOS R5m2".into()),
        lens_model_raw: Some("RF200-800mm F6.3-9 IS USM".into()),
        ..Default::default()
    };
    assert!(!needs_exiftool_fallback(".cr3", Some(&complete_cr3)));

    let legacy_20d_cr2 = ExtractedMetadata {
        captured_at: Some("2005-08-10T10:15:30".into()),
        camera_model: Some("Canon EOS 20D".into()),
        lens_model_raw: None,
        ..Default::default()
    };
    assert!(needs_exiftool_fallback(".cr2", Some(&legacy_20d_cr2)));
    assert!(needs_exiftool_fallback(".crw", None));

    // EOS 90D + 3rd-party lens (empty LensModel in CR3/JPG) and legacy EOS 40D JPEG-only
    let eos_90d_sigma = ExtractedMetadata {
        captured_at: Some("2019-10-13T10:00:00".into()),
        camera_model: Some("Canon EOS 90D".into()),
        lens_model_raw: None,
        ..Default::default()
    };
    assert!(needs_exiftool_fallback(".cr3", Some(&eos_90d_sigma)));
    assert!(needs_exiftool_fallback(".jpg", Some(&eos_90d_sigma)));

    // Fixed-lens compact camera / smartphone JPEG must NOT fall back to ExifTool
    let compact_jpg = ExtractedMetadata {
        captured_at: Some("2015-05-01T12:00:00".into()),
        camera_model: Some("Canon PowerShot G7 X".into()),
        lens_model_raw: None,
        ..Default::default()
    };
    assert!(!needs_exiftool_fallback(".jpg", Some(&compact_jpg)));
}

#[test]
fn exiftool_json_falls_back_to_lens_id_when_lens_model_is_empty() {
    let json = br#"[{
            "Model": "Canon EOS 90D",
            "DateTimeOriginal": "2019:10:13 11:20:00",
            "LensModel": "",
            "LensID": "Sigma 17-50mm f/2.8 EX DC OS HSM",
            "FocalLength": "33.0 mm",
            "FNumber": 5.6,
            "ExposureTime": "1/80",
            "ISO": 200
        }]"#;
    let meta = parse_exiftool_json(json, "exiftool-stay-open").unwrap();
    assert_eq!(
        meta.lens_model_raw.as_deref(),
        Some("Sigma 17-50mm f/2.8 EX DC OS HSM")
    );
}

#[test]
fn resolves_and_applies_lens_aliases_preserving_raw() {
    let mut aliases = HashMap::new();
    aliases.insert(
        "Unknown 100-400mm".to_string(),
        "EF100-400mm f/4.5-5.6L IS USM".to_string(),
    );
    aliases.insert(
        "15-30mm".to_string(),
        "  SIGMA 15-30mm F3.5-4.5 EX DG ASPHERICAL  ".to_string(),
    );

    assert_eq!(
        resolve_lens_alias("  Unknown 100-400mm ", &aliases).as_deref(),
        Some("EF100-400mm f/4.5-5.6L IS USM")
    );
    assert_eq!(
        resolve_lens_alias("15-30mm", &aliases).as_deref(),
        Some("SIGMA 15-30mm F3.5-4.5 EX DG ASPHERICAL")
    );
    assert_eq!(
        resolve_lens_alias("RF200-800mm F6.3-9 IS USM", &aliases).as_deref(),
        Some("RF200-800mm F6.3-9 IS USM")
    );
    assert_eq!(resolve_lens_alias("   ", &aliases), None);

    let mut meta = ExtractedMetadata {
        lens_model_raw: Some("Unknown 100-400mm".into()),
        lens_model: Some("Unknown 100-400mm".into()),
        ..Default::default()
    };
    apply_lens_aliases(&mut meta, &aliases);
    assert_eq!(meta.lens_model_raw.as_deref(), Some("Unknown 100-400mm"));
    assert_eq!(
        meta.lens_model.as_deref(),
        Some("EF100-400mm f/4.5-5.6L IS USM")
    );

    // Removing the alias reverts lens_model back to lens_model_raw
    apply_lens_aliases(&mut meta, &HashMap::new());
    assert_eq!(meta.lens_model_raw.as_deref(), Some("Unknown 100-400mm"));
    assert_eq!(meta.lens_model.as_deref(), Some("Unknown 100-400mm"));
}

#[test]
fn splits_lens_and_extender_variants_cleanly() {
    assert_eq!(
        split_lens_extender("RF100-500mm F4.5-7.1 L IS USM + EXTENDER RF1.4x"),
        (
            "RF100-500mm F4.5-7.1 L IS USM".to_string(),
            Some("EXTENDER RF1.4x".to_string())
        )
    );
    assert_eq!(
        split_lens_extender("RF200-800mm F6.3-9 IS USM + EXTENDER RF2x"),
        (
            "RF200-800mm F6.3-9 IS USM".to_string(),
            Some("EXTENDER RF2x".to_string())
        )
    );
    assert_eq!(
        split_lens_extender("EF100-400mm f/4.5-5.6L IS II USM +1.4x III"),
        (
            "EF100-400mm f/4.5-5.6L IS II USM".to_string(),
            Some("EXTENDER EF1.4x III".to_string())
        )
    );
    assert_eq!(
        split_lens_extender("EF100-400mm f/4.5-5.6L IS II USM +2x III"),
        (
            "EF100-400mm f/4.5-5.6L IS II USM".to_string(),
            Some("EXTENDER EF2x III".to_string())
        )
    );
    assert_eq!(
        split_lens_extender("EF100-400mm f/4.5-5.6L IS USM +1.4x"),
        (
            "EF100-400mm f/4.5-5.6L IS USM".to_string(),
            Some("EXTENDER EF1.4x".to_string())
        )
    );
    assert_eq!(
        split_lens_extender("60-600mm F4.5-6.3 DG OS HSM | Sports 018 +2x"),
        (
            "60-600mm F4.5-6.3 DG OS HSM | Sports 018".to_string(),
            Some("Teleconverter 2x".to_string())
        )
    );
    assert_eq!(
        split_lens_extender("RF24-70mm F2.8 L IS USM"),
        ("RF24-70mm F2.8 L IS USM".to_string(), None)
    );
    assert_eq!(
        split_lens_extender("Some Lens + Hood"),
        ("Some Lens + Hood".to_string(), None)
    );
}

#[test]
fn infers_camera_crop_factors_and_resolves_35mm_equivalent() {
    // Canon Full Frame (1.0x)
    assert_eq!(infer_camera_crop_factor("Canon EOS R5m2"), Some(1.0));
    assert_eq!(infer_camera_crop_factor("Canon EOS R6m2"), Some(1.0));
    assert_eq!(infer_camera_crop_factor("Canon EOS 6D Mark II"), Some(1.0));
    assert_eq!(infer_camera_crop_factor("Canon EOS R"), Some(1.0));
    assert_eq!(infer_camera_crop_factor("Canon EOS-1Ds Mark III"), Some(1.0));

    // Canon APS-C (1.6x) & APS-H (1.3x)
    assert_eq!(infer_camera_crop_factor("Canon EOS R7"), Some(1.6));
    assert_eq!(infer_camera_crop_factor("Canon EOS R10"), Some(1.6));
    assert_eq!(infer_camera_crop_factor("Canon EOS 7D Mark II"), Some(1.6));
    assert_eq!(infer_camera_crop_factor("Canon EOS 90D"), Some(1.6));
    assert_eq!(infer_camera_crop_factor("Canon EOS 10D"), Some(1.6));
    assert_eq!(infer_camera_crop_factor("Canon EOS-1D Mark II"), Some(1.3));

    // Nikon / Sony / MFT / Medium Format / Compacts
    assert_eq!(infer_camera_crop_factor("NIKON D3"), Some(1.0));
    assert_eq!(infer_camera_crop_factor("NIKON D80"), Some(1.5));
    assert_eq!(infer_camera_crop_factor("NIKON Z 50"), Some(1.5));
    assert_eq!(infer_camera_crop_factor("NIKON Z 8"), Some(1.0));
    assert_eq!(infer_camera_crop_factor("ILCE-7"), Some(1.0));
    assert_eq!(infer_camera_crop_factor("ILCE-6700"), Some(1.5));
    assert_eq!(infer_camera_crop_factor("OM-1"), Some(2.0));
    assert_eq!(infer_camera_crop_factor("MAMIYA ZD"), Some(0.72));
    assert_eq!(infer_camera_crop_factor("DiMAGE X"), Some(6.49));
    assert_eq!(infer_camera_crop_factor("Unknown Mystery Cam"), None);

    // Priority: ConfigCrop > Exif35mm > BuiltinCrop
    let empty = HashMap::new();
    let r7 = resolve_focal_length_35mm(500.0, None, Some("Canon EOS R7"), &empty).unwrap();
    assert_eq!(r7.source, Focal35Source::BuiltinCrop);
    assert!((r7.focal_35mm - 800.0).abs() < 1e-6);
    assert!(!is_full_frame_crop(r7.crop_factor));

    let fz1 = resolve_focal_length_35mm(55.2, Some(420.0), Some("DMC-FZ1"), &empty).unwrap();
    assert_eq!(fz1.source, Focal35Source::Exif35mm);
    assert!((fz1.focal_35mm - 420.0).abs() < 1e-6);

    let mut custom = HashMap::new();
    custom.insert("Unknown Mystery Cam".to_string(), 2.7);
    let cust = resolve_focal_length_35mm(10.0, Some(30.0), Some("Unknown Mystery Cam"), &custom)
        .unwrap();
    assert_eq!(cust.source, Focal35Source::ConfigCrop);
    assert!((cust.focal_35mm - 27.0).abs() < 1e-6);

    // Fail Closed: unknown camera without EXIF 35mm returns None
    assert!(resolve_focal_length_35mm(10.0, None, Some("Unknown Mystery Cam"), &empty).is_none());
}

/// Build a minimal little-endian TIFF container with a single IFD0 containing ASCII tags
/// (plus an optional ExifIFD sub-IFD with ASCII tags).
fn build_minimal_tiff(ifd0_ascii: &[(u16, &str)], exif_ifd_ascii: &[(u16, &str)]) -> Vec<u8> {
    let mut buf = Vec::new();
    // TIFF header: "II", 42, IFD0 offset = 8
    buf.extend_from_slice(b"II");
    buf.extend_from_slice(&42u16.to_le_bytes());
    buf.extend_from_slice(&8u32.to_le_bytes());

    let has_exif = !exif_ifd_ascii.is_empty();
    let ifd0_count = ifd0_ascii.len() + usize::from(has_exif);
    let ifd0_start = buf.len();
    let ifd0_size = 2 + ifd0_count * 12 + 4;
    buf.resize(ifd0_start + ifd0_size, 0);

    let mut entries: Vec<(u16, u16, u32, [u8; 4])> = Vec::new();
    for &(tag, val) in ifd0_ascii {
        let mut bytes = val.as_bytes().to_vec();
        bytes.push(0);
        let count = bytes.len() as u32;
        let value_or_off = if bytes.len() <= 4 {
            let mut inline = [0u8; 4];
            inline[..bytes.len()].copy_from_slice(&bytes);
            inline
        } else {
            let off = buf.len() as u32;
            buf.extend_from_slice(&bytes);
            off.to_le_bytes()
        };
        entries.push((tag, 2, count, value_or_off));
    }

    if has_exif {
        let exif_start = buf.len();
        let exif_size = 2 + exif_ifd_ascii.len() * 12 + 4;
        buf.resize(exif_start + exif_size, 0);
        let mut exif_entries: Vec<(u16, u16, u32, [u8; 4])> = Vec::new();
        for &(tag, val) in exif_ifd_ascii {
            let mut bytes = val.as_bytes().to_vec();
            bytes.push(0);
            let count = bytes.len() as u32;
            let value_or_off = if bytes.len() <= 4 {
                let mut inline = [0u8; 4];
                inline[..bytes.len()].copy_from_slice(&bytes);
                inline
            } else {
                let off = buf.len() as u32;
                buf.extend_from_slice(&bytes);
                off.to_le_bytes()
            };
            exif_entries.push((tag, 2, count, value_or_off));
        }
        exif_entries.sort_by_key(|e| e.0);
        buf[exif_start..exif_start + 2]
            .copy_from_slice(&(exif_entries.len() as u16).to_le_bytes());
        for (idx, (tag, typ, cnt, val)) in exif_entries.into_iter().enumerate() {
            let pos = exif_start + 2 + idx * 12;
            buf[pos..pos + 2].copy_from_slice(&tag.to_le_bytes());
            buf[pos + 2..pos + 4].copy_from_slice(&typ.to_le_bytes());
            buf[pos + 4..pos + 8].copy_from_slice(&cnt.to_le_bytes());
            buf[pos + 8..pos + 12].copy_from_slice(&val);
        }
        entries.push((0x8769, 4, 1, (exif_start as u32).to_le_bytes()));
    }

    entries.sort_by_key(|e| e.0);
    buf[ifd0_start..ifd0_start + 2].copy_from_slice(&(entries.len() as u16).to_le_bytes());
    for (idx, (tag, typ, cnt, val)) in entries.into_iter().enumerate() {
        let pos = ifd0_start + 2 + idx * 12;
        buf[pos..pos + 2].copy_from_slice(&tag.to_le_bytes());
        buf[pos + 2..pos + 4].copy_from_slice(&typ.to_le_bytes());
        buf[pos + 4..pos + 8].copy_from_slice(&cnt.to_le_bytes());
        buf[pos + 8..pos + 12].copy_from_slice(&val);
    }
    buf
}

fn wrap_isobmff_box(box_type: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let total = (8 + payload.len()) as u32;
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(box_type);
    out.extend_from_slice(payload);
    out
}

#[test]
fn d5_extracts_capture_offset_in_native_cr3_and_exiftool_without_guessing() {
    // 1. Strict EXIF offset parser
    assert_eq!(parse_exif_offset_minutes_strict("+09:00"), Some(540));
    assert_eq!(parse_exif_offset_minutes_strict("+00:00"), Some(0));
    assert_eq!(parse_exif_offset_minutes_strict("-05:30"), Some(-330));
    assert_eq!(parse_exif_offset_minutes_strict("-00:00"), None);
    assert_eq!(parse_exif_offset_minutes_strict("   :  "), None);
    assert_eq!(parse_exif_offset_minutes_strict("+0900"), None);
    assert_eq!(parse_exif_offset_minutes_strict("Z"), None);

    // 2. Native TIFF/EXIF: DateTimeOriginal + SubSecTimeOriginal + OffsetTimeOriginal
    let tiff_orig = build_minimal_tiff(
        &[(0x0110, "Canon EOS R5")],
        &[
            (0x9003, "2026:06:01 12:34:56"),
            (0x9291, "07"),
            (0x9011, "+09:00"),
        ],
    );
    let dir = tempfile::tempdir().unwrap();
    let tiff_path = dir.path().join("orig.tif");
    std::fs::write(&tiff_path, &tiff_orig).unwrap();
    let m_orig = extract_native(&tiff_path, ".tif").unwrap();
    assert_eq!(m_orig.captured_at.as_deref(), Some("2026-06-01T12:34:56"));
    assert_eq!(m_orig.captured_subsec.as_deref(), Some("07"));
    assert_eq!(m_orig.captured_offset_minutes, Some(540));

    // Native TIFF/EXIF: DateTimeDigitized MUST NOT borrow OffsetTimeOriginal
    let tiff_dig = build_minimal_tiff(
        &[(0x0110, "Canon EOS R5")],
        &[(0x9004, "2026:06:01 12:34:56"), (0x9011, "+09:00")],
    );
    let dig_path = dir.path().join("dig.tif");
    std::fs::write(&dig_path, &tiff_dig).unwrap();
    let m_dig = extract_native(&dig_path, ".tif").unwrap();
    assert_eq!(m_dig.captured_at.as_deref(), Some("2026-06-01T12:34:56"));
    assert_eq!(m_dig.captured_offset_minutes, None);

    // 3. CR3 native: CMT1 (DateTime + OffsetTime=-05:00) overridden by CMT2 (DateTimeOriginal + OffsetTimeOriginal=+00:00)
    let cmt1_tiff = build_minimal_tiff(
        &[(0x0110, "Canon EOS R6m2"), (0x0132, "2026:06:01 00:00:01")],
        &[(0x9010, "-05:00")],
    );
    let cmt2_tiff = build_minimal_tiff(
        &[
            (0x9003, "2026:06:01 01:02:03"),
            (0x9291, "009"),
            (0x9011, "+00:00"),
        ],
        &[],
    );
    let mut uuid_payload = Vec::new();
    uuid_payload.extend_from_slice(&CANON_CR3_UUID);
    uuid_payload.extend_from_slice(&wrap_isobmff_box(b"CMT1", &cmt1_tiff));
    uuid_payload.extend_from_slice(&wrap_isobmff_box(b"CMT2", &cmt2_tiff));
    let moov = wrap_isobmff_box(b"moov", &wrap_isobmff_box(b"uuid", &uuid_payload));
    let cr3_path = dir.path().join("sample.cr3");
    std::fs::write(&cr3_path, &moov).unwrap();
    let m_cr3 = extract_native(&cr3_path, ".cr3").unwrap();
    assert_eq!(m_cr3.extractor, "native-cr3");
    assert_eq!(m_cr3.captured_at.as_deref(), Some("2026-06-01T01:02:03"));
    assert_eq!(m_cr3.captured_subsec.as_deref(), Some("009"));
    assert_eq!(m_cr3.captured_offset_minutes, Some(0));

    // CR3 native: CMT2 DateTimeOriginal WITHOUT OffsetTimeOriginal MUST clear CMT1 offset (not keep -05:00)
    let cmt2_no_off = build_minimal_tiff(&[(0x9003, "2026:06:01 01:02:03")], &[]);
    let mut uuid_payload2 = Vec::new();
    uuid_payload2.extend_from_slice(&CANON_CR3_UUID);
    uuid_payload2.extend_from_slice(&wrap_isobmff_box(b"CMT1", &cmt1_tiff));
    uuid_payload2.extend_from_slice(&wrap_isobmff_box(b"CMT2", &cmt2_no_off));
    let moov2 = wrap_isobmff_box(b"moov", &wrap_isobmff_box(b"uuid", &uuid_payload2));
    let cr3_path2 = dir.path().join("sample_no_off.cr3");
    std::fs::write(&cr3_path2, &moov2).unwrap();
    let m_cr3_no_off = extract_native(&cr3_path2, ".cr3").unwrap();
    assert_eq!(m_cr3_no_off.captured_at.as_deref(), Some("2026-06-01T01:02:03"));
    assert_eq!(m_cr3_no_off.captured_offset_minutes, None);

    // 4. ExifTool JSON: DateTimeOriginal pairs with OffsetTimeOriginal, CreateDate does NOT
    let et_orig = parse_exiftool_json(
        br#"[{"DateTimeOriginal":"2026:06:01 23:59:59","SubSecTimeOriginal":"05","OffsetTimeOriginal":"-05:00"}]"#,
        "exiftool",
    )
    .unwrap();
    assert_eq!(et_orig.captured_at.as_deref(), Some("2026-06-01T23:59:59"));
    assert_eq!(et_orig.captured_subsec.as_deref(), Some("05"));
    assert_eq!(et_orig.captured_offset_minutes, Some(-300));

    let et_create = parse_exiftool_json(
        br#"[{"CreateDate":"2026:06:01 23:59:59","OffsetTimeOriginal":"+09:00"}]"#,
        "exiftool",
    )
    .unwrap();
    assert_eq!(et_create.captured_at.as_deref(), Some("2026-06-01T23:59:59"));
    assert_eq!(et_create.captured_offset_minutes, None);

    // 5. merge_metadata never attaches offset/subsec from a different timestamp or tag family
    let primary = ExtractedMetadata {
        captured_at: Some("2026-06-01T12:00:00".into()),
        capture_time_origin: Some(CaptureTimeOrigin::Original),
        ..Default::default()
    };
    let fallback_diff = ExtractedMetadata {
        captured_at: Some("2026-06-01T12:00:01".into()),
        captured_offset_minutes: Some(540),
        capture_time_origin: Some(CaptureTimeOrigin::Original),
        ..Default::default()
    };
    let merged_diff = merge_metadata(primary.clone(), Some(fallback_diff));
    assert_eq!(merged_diff.captured_offset_minutes, None);

    let fallback_same = ExtractedMetadata {
        captured_at: Some("2026-06-01T12:00:00".into()),
        captured_offset_minutes: Some(540),
        capture_time_origin: Some(CaptureTimeOrigin::Original),
        ..Default::default()
    };
    let merged_same = merge_metadata(primary, Some(fallback_same));
    assert_eq!(merged_same.captured_offset_minutes, Some(540));

    // Review item 2: same second from DIFFERENT tag families MUST NOT cross-borrow subsec/offset!
    // Direction A: primary = CreateDate (Digitized), fallback = DateTimeOriginal (Original)
    let p_create = parse_exiftool_json(
        br#"[{"CreateDate":"2026:01:01 12:00:00"}]"#,
        "exiftool",
    )
    .unwrap();
    let fb_orig = parse_exiftool_json(
        br#"[{"DateTimeOriginal":"2026:01:01 12:00:00","SubSecTimeOriginal":"07","OffsetTimeOriginal":"+09:00"}]"#,
        "exiftool",
    )
    .unwrap();
    let merged_a = merge_metadata(p_create, Some(fb_orig));
    assert_eq!(merged_a.captured_at.as_deref(), Some("2026-01-01T12:00:00"));
    assert_eq!(merged_a.captured_subsec, None);
    assert_eq!(merged_a.captured_offset_minutes, None);

    // Direction B (reverse): primary = DateTimeOriginal (Original), fallback = CreateDate (Digitized)
    let p_orig = parse_exiftool_json(
        br#"[{"DateTimeOriginal":"2026:01:01 12:00:00"}]"#,
        "exiftool",
    )
    .unwrap();
    let fb_dig = parse_exiftool_json(
        br#"[{"CreateDate":"2026:01:01 12:00:00","SubSecTimeDigitized":"09","OffsetTimeDigitized":"-05:00"}]"#,
        "exiftool",
    )
    .unwrap();
    let merged_b = merge_metadata(p_orig, Some(fb_dig));
    assert_eq!(merged_b.captured_at.as_deref(), Some("2026-01-01T12:00:00"));
    assert_eq!(merged_b.captured_subsec, None);
    assert_eq!(merged_b.captured_offset_minutes, None);
}


#[test]
fn missing_exiftool_falls_back_to_native_and_handles_corrupt_inputs_gracefully() {
    let dir = tempfile::tempdir().unwrap();

    // Build a valid minimal CR3 with Canon EOS R5 and missing LensModel (triggers Auto fallback)
    let cmt1 = build_minimal_tiff(&[(0x010F, "Canon"), (0x0110, "Canon EOS R5")], &[]);
    let cmt2 = build_minimal_tiff(&[(0x9003, "2025:06:01 12:34:56"), (0x9011, "+09:00")], &[]);
    let mut uuid_payload = Vec::new();
    uuid_payload.extend_from_slice(&CANON_CR3_UUID);
    uuid_payload.extend_from_slice(&wrap_isobmff_box(b"CMT1", &cmt1));
    uuid_payload.extend_from_slice(&wrap_isobmff_box(b"CMT2", &cmt2));
    let moov = wrap_isobmff_box(b"moov", &wrap_isobmff_box(b"uuid", &uuid_payload));
    let cr3_path = dir.path().join("sample.cr3");
    std::fs::write(&cr3_path, &moov).unwrap();

    let missing_bin = dir
        .path()
        .join("definitely-missing-exiftool-binary")
        .to_string_lossy()
        .into_owned();

    // 1. ExifBackend::None always returns None
    let cfg_none = ExifConfig {
        backend: ExifBackend::None,
        exiftool_path: missing_bin.clone(),
        ..Default::default()
    };
    assert!(extract_metadata(&cr3_path, ".cr3", &cfg_none).is_none());
    assert!(MetadataSession::new(cfg_none).extract(&cr3_path, ".cr3").is_none());

    // 2. ExifBackend::ExifTool with missing binary returns None without panicking
    let cfg_et = ExifConfig {
        backend: ExifBackend::ExifTool,
        exiftool_path: missing_bin.clone(),
        persistent_exiftool: true,
        ..Default::default()
    };
    assert!(extract_metadata(&cr3_path, ".cr3", &cfg_et).is_none());
    assert!(MetadataSession::new(cfg_et).extract(&cr3_path, ".cr3").is_none());

    // 3. ExifBackend::Auto falls back cleanly to native when ExifTool is absent
    let cfg_auto = ExifConfig {
        backend: ExifBackend::Auto,
        exiftool_path: missing_bin,
        persistent_exiftool: true,
        ..Default::default()
    };
    let meta_oneshot = extract_metadata(&cr3_path, ".cr3", &cfg_auto).unwrap();
    let meta_session = MetadataSession::new(cfg_auto).extract(&cr3_path, ".cr3").unwrap();
    assert_eq!(meta_oneshot.extractor, "native-cr3");
    assert_eq!(meta_oneshot.camera_model.as_deref(), Some("Canon EOS R5"));
    assert_eq!(meta_oneshot.captured_at.as_deref(), Some("2025-06-01T12:34:56"));
    assert_eq!(meta_oneshot.captured_offset_minutes, Some(540));
    assert_eq!(meta_session.camera_model, meta_oneshot.camera_model);
    assert_eq!(meta_session.captured_at, meta_oneshot.captured_at);

    // 4. Malformed / truncated CR3 and empty files return None safely
    let empty_cr3 = dir.path().join("empty.cr3");
    std::fs::write(&empty_cr3, b"").unwrap();
    assert!(extract_native(&empty_cr3, ".cr3").is_none());

    let bad_box_cr3 = dir.path().join("bad_box.cr3");
    // box size = 3 (< 8, invalid header)
    std::fs::write(&bad_box_cr3, [0, 0, 0, 3, b'm', b'o', b'o', b'v']).unwrap();
    assert!(extract_native(&bad_box_cr3, ".cr3").is_none());
}

#[test]
fn merge_metadata_preserves_primary_priority_and_strips_video_fields_for_stills() {
    let primary = ExtractedMetadata {
        extractor: "exiftool".into(),
        captured_at: Some("2025-06-01T12:00:00".into()),
        captured_subsec: Some("12".into()),
        captured_offset_minutes: None,
        capture_time_origin: Some(CaptureTimeOrigin::Original),
        camera_model: Some("Canon EOS R5".into()),
        lens_model_raw: Some("RF100-500mm".into()),
        duration_ms: Some(1000),
        fps: Some(29.97),
        ..Default::default()
    };
    let fallback_compat = ExtractedMetadata {
        extractor: "native-cr3".into(),
        captured_at: Some("2025-06-01T12:00:00".into()),
        captured_subsec: Some("12".into()),
        captured_offset_minutes: Some(540),
        capture_time_origin: Some(CaptureTimeOrigin::Original),
        camera_make: Some("Canon".into()),
        camera_model: Some("Ignored Fallback".into()),
        iso: Some(800),
        ..Default::default()
    };

    let mut merged = merge_metadata(primary.clone(), Some(fallback_compat));
    assert_eq!(merged.camera_model.as_deref(), Some("Canon EOS R5"));
    assert_eq!(merged.camera_make.as_deref(), Some("Canon"));
    assert_eq!(merged.iso, Some(800));
    assert_eq!(merged.captured_offset_minutes, Some(540));

    // Incompatible subsec must not borrow fallback offset
    let fallback_conflict = ExtractedMetadata {
        captured_at: Some("2025-06-01T12:00:00".into()),
        captured_subsec: Some("99".into()),
        captured_offset_minutes: Some(540),
        capture_time_origin: Some(CaptureTimeOrigin::Original),
        ..Default::default()
    };
    let merged_conflict = merge_metadata(primary, Some(fallback_conflict));
    assert_eq!(merged_conflict.captured_offset_minutes, None);

    // Video-only fields stripped for stills, preserved for video extensions
    let mut video_meta = merged.clone();
    strip_video_only_fields_for_stills(&mut video_meta, ".mp4");
    assert_eq!(video_meta.duration_ms, Some(1000));
    assert_eq!(video_meta.fps, Some(29.97));

    strip_video_only_fields_for_stills(&mut merged, ".cr3");
    assert_eq!(merged.duration_ms, None);
    assert_eq!(merged.fps, None);
}

#[test]
fn parse_exiftool_json_handles_malformed_empty_and_unknown_lens_values() {
    assert!(parse_exiftool_json(b"not json", "exiftool").is_none());
    assert!(parse_exiftool_json(b"[]", "exiftool").is_none());

    let unknown_lens = br#"[{
        "Make": "Canon",
        "Model": "Canon EOS 20D",
        "LensModel": "Unknown (123)",
        "FocalLength": "invalid",
        "Duration": "bad"
    }]"#;
    let parsed = parse_exiftool_json(unknown_lens, "exiftool").unwrap();
    assert_eq!(parsed.camera_model.as_deref(), Some("Canon EOS 20D"));
    assert_eq!(parsed.lens_model_raw, None);
    assert_eq!(parsed.focal_length_mm, None);
    assert_eq!(parsed.duration_ms, None);
}
