use super::*;
use crate::Database;
use rusqlite::params;
use serde_json::json;

#[test]
fn management_timestamp_roundtrip_extremes_and_precision() {
    // 1. Range endpoints (i64::MIN, i64::MAX), epoch 0, pre-1970 negative, nanosecond precision.
    let samples = [
        i64::MIN,
        i64::MIN + 1,
        -1_000_000_001,
        -1,
        0,
        1,
        1_765_700_000_123_456_789,
        1_765_700_000_000_000_001,
        i64::MAX - 1,
        i64::MAX,
    ];
    for nanos in samples {
        let formatted = format_utc_ns(nanos);
        let reparsed = parse_rfc3339_utc_input(&formatted).unwrap();
        assert_eq!(
            reparsed, nanos,
            "roundtrip mismatch for {nanos} ({formatted})"
        );
        assert_eq!(format_utc_ns(reparsed), formatted);
    }

    // Exact string check on sub-microsecond nanosecond precision (B6 requirement).
    let exact = "2026-12-13T10:20:30.123456789+00:00";
    let ns = parse_rfc3339_utc_input(exact).unwrap();
    assert_eq!(format_utc_ns(ns), exact);

    // CLI/user RFC 3339 input accepts Z and explicit offsets and converts to exact UTC ns.
    assert_eq!(
        parse_rfc3339_utc_input("2026-12-15T09:00:00+09:00").unwrap(),
        parse_rfc3339_utc_input("2026-12-15T00:00:00Z").unwrap()
    );
}

#[test]
fn management_timestamp_rejects_invalid_input_and_overflow() {
    for raw in [
        "",
        " 2026-12-13T10:20:30+00:00 ",
        "2026-12-13T10:20:30",
        "2026-12-13T10:20:30.1234567890Z",
        "1677-09-21T00:12:43.145224191+00:00",
        "2262-04-11T23:47:16.854775808+00:00",
        "9999-12-31T23:59:59+00:00",
        "not-a-timestamp",
    ] {
        assert!(parse_rfc3339_utc_input(raw).is_err(), "{raw}");
    }
}

#[test]
fn offset_minutes_roundtrip_distinguishes_unknown_from_utc_and_rejects_malformed() {
    let loc = TimeFieldLocation::new("content_metadata", "captured_offset_minutes", "77");

    // Round-trip valid offsets including boundaries, negative offsets, half-hour, and UTC 0.
    for (text, expected_mins) in [
        ("-23:59", -1439),
        ("-12:00", -720),
        ("-09:30", -570),
        ("-05:00", -300),
        ("+00:00", 0),
        ("+05:30", 330),
        ("+09:00", 540),
        ("+14:00", 840),
        ("+23:59", 1439),
    ] {
        let parsed = parse_exif_offset_minutes(text, &loc).unwrap();
        assert_eq!(parsed, expected_mins);
        assert_eq!(format_offset_minutes(parsed).unwrap(), text);
    }

    // Malformed / out-of-range / unknown-placeholder offsets must fail with target location.
    for bad in [
        "",
        "   :  ",
        "-00:00",
        "Z",
        "UTC",
        "+0900",
        "+9:00",
        "+24:00",
        "-24:00",
        "+09:60",
        " +09:00",
        "+09:00 ",
    ] {
        let err = parse_exif_offset_minutes(bad, &loc).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("content_metadata.captured_offset_minutes")
                && msg.contains("row 77"),
            "missing location in error for '{bad}': {msg}"
        );
    }

    assert!(format_offset_minutes(-1440).is_err());
    assert!(format_offset_minutes(1440).is_err());
}

#[test]
fn capture_timestamp_preserves_local_classification_date_across_date_boundaries_and_distinguishes_null_vs_utc() {
    // 1. Positive offset crossing backward over New Year's midnight:
    //    Local camera time: 2026-01-01T00:15:00 +09:00 -> UTC: 2025-12-31T15:15:00+00:00
    //    Classification date MUST stay camera-local 2026-01-01 (year 2026)!
    let tokyo_ny = CaptureTimestamp {
        captured_at: Some("2026-01-01T00:15:00".into()),
        captured_subsec: Some("07".into()),
        captured_offset_minutes: Some(540),
    };
    assert_eq!(
        tokyo_ny.local_classification_date(),
        NaiveDate::from_ymd_opt(2026, 1, 1)
    );
    assert_eq!(tokyo_ny.local_classification_year(), Some(2026));
    assert_eq!(
        format_utc_ns(tokyo_ny.to_utc_ns().unwrap().unwrap()),
        "2025-12-31T15:15:00.070+00:00"
    );

    // 2. Negative offset crossing forward over New Year's midnight:
    //    Local camera time: 2026-12-31T23:30:00 -05:00 -> UTC: 2027-01-01T04:30:00+00:00
    //    Classification date MUST stay camera-local 2026-12-31 (year 2026)!
    let nyc_nye = CaptureTimestamp {
        captured_at: Some("2026-12-31T23:30:00".into()),
        captured_subsec: Some("7".into()),
        captured_offset_minutes: Some(-300),
    };
    assert_eq!(
        nyc_nye.local_classification_date(),
        NaiveDate::from_ymd_opt(2026, 12, 31)
    );
    assert_eq!(nyc_nye.local_classification_year(), Some(2026));
    assert_eq!(
        format_utc_ns(nyc_nye.to_utc_ns().unwrap().unwrap()),
        "2027-01-01T04:30:00.700+00:00"
    );

    // 3. Explicit UTC (Some(0)) vs Unknown (None):
    let explicit_utc = CaptureTimestamp {
        captured_at: Some("2026-06-15T12:00:00".into()),
        captured_subsec: None,
        captured_offset_minutes: Some(0),
    };
    assert_eq!(
        format_utc_ns(explicit_utc.to_utc_ns().unwrap().unwrap()),
        "2026-06-15T12:00:00+00:00"
    );

    let unknown_offset = CaptureTimestamp {
        captured_at: Some("2026-06-15T12:00:00".into()),
        captured_subsec: None,
        captured_offset_minutes: None,
    };
    assert_eq!(
        unknown_offset.local_classification_date(),
        NaiveDate::from_ymd_opt(2026, 6, 15)
    );
    assert_eq!(
        unknown_offset.to_utc_ns().unwrap(),
        None,
        "unknown offset must NOT assume UTC or PC local timezone"
    );

    // 4. Zero-date ("0000-00-00T00:00:00") is distinct from NULL and has no valid date/UTC.
    let zero_date = CaptureTimestamp {
        captured_at: Some("0000-00-00T00:00:00".into()),
        captured_subsec: None,
        captured_offset_minutes: Some(540),
    };
    assert!(!is_valid_capture_timestamp("0000-00-00T00:00:00"));
    assert_eq!(zero_date.local_classification_date(), None);
    assert_eq!(zero_date.to_utc_ns().unwrap(), None);
}

#[test]
fn subsec_leading_zeros_and_exif_offset_extraction_rules() {
    let loc = TimeFieldLocation::new("content_metadata", "captured_subsec", "10");

    // Preserves leading zeros and NULL; rejects empty / non-digit / > 9 digits.
    assert_eq!(validate_capture_subsec(None, &loc).unwrap(), None);
    assert_eq!(
        validate_capture_subsec(Some("07"), &loc).unwrap().as_deref(),
        Some("07")
    );
    assert_eq!(
        validate_capture_subsec(Some("007"), &loc).unwrap().as_deref(),
        Some("007")
    );
    assert!(validate_capture_subsec(Some(""), &loc).is_err());
    assert!(validate_capture_subsec(Some(".07"), &loc).is_err());
    assert!(validate_capture_subsec(Some("1234567890"), &loc).is_err());

    // EXIF extraction: matches DateTimeOriginal + SubSecTimeOriginal (strict leading zeros).
    let raw_ok = json!({
        "DateTimeOriginal": "2026:12:13 00:01:00",
        "SubSecTimeOriginal": "07",
        "OffsetTimeOriginal": "+09:00"
    });
    assert_eq!(
        extract_matching_exif_offset(&raw_ok, Some("2026-12-13T00:01:00"), Some("07"), &loc)
            .unwrap(),
        Some(540)
    );
    // JSON integer 7 ("7") must NOT match "07".
    let raw_int_subsec = json!({
        "DateTimeOriginal": "2026:12:13 00:01:00",
        "SubSecTimeOriginal": 7,
        "OffsetTimeOriginal": "+09:00"
    });
    assert_eq!(
        extract_matching_exif_offset(
            &raw_int_subsec,
            Some("2026-12-13T00:01:00"),
            Some("07"),
            &loc
        )
        .unwrap(),
        None
    );
    assert_eq!(
        extract_matching_exif_offset(
            &raw_int_subsec,
            Some("2026-12-13T00:01:00"),
            Some("7"),
            &loc
        )
        .unwrap(),
        Some(540)
    );
    // Malformed OffsetTimeOriginal on matching DateTimeOriginal stops with location error.
    let raw_bad_offset = json!({
        "DateTimeOriginal": "2026:12:13 00:01:00",
        "SubSecTimeOriginal": "07",
        "OffsetTimeOriginal": "+25:00"
    });
    assert!(extract_matching_exif_offset(
        &raw_bad_offset,
        Some("2026-12-13T00:01:00"),
        Some("07"),
        &loc
    )
    .is_err());
}

#[test]
fn catalog_sqlite_strict_roundtrip_for_timestamps_and_offset_check_constraints() {
    let db = Database::open_in_memory().unwrap();
    let created = parse_rfc3339_utc_input("2026-12-13T10:20:30.123456789+00:00").unwrap();

    // Insert 3 assets: unknown offset (NULL), explicit UTC (0), negative offset (-1439).
    for (pid, offset) in [("p-null", None), ("p-utc", Some(0i32)), ("p-neg", Some(-1439i32))] {
        db.conn()
            .execute(
                "INSERT INTO assets (public_id, captured_at, captured_subsec, captured_offset_minutes, created_at, updated_at)
                     VALUES (?1, '2026-12-31T23:59:59', '07', ?2, ?3, ?3)",
                params![pid, offset, created],
            )
            .unwrap();
    }

    // Verify exact SQLite roundtrip distinguishes NULL from 0 and preserves leading-zero subsec + ns.
    let read_back: Vec<(String, Option<String>, Option<i32>, i64)> = {
        let mut stmt = db
            .conn()
            .prepare(
                "SELECT public_id, captured_subsec, captured_offset_minutes, created_at
                     FROM assets ORDER BY id ASC",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    assert_eq!(
        read_back,
        vec![
            ("p-null".into(), Some("07".into()), None, created),
            ("p-utc".into(), Some("07".into()), Some(0), created),
            ("p-neg".into(), Some("07".into()), Some(-1439), created),
        ]
    );
    assert_eq!(
        format_utc_ns(read_back[0].3),
        "2026-12-13T10:20:30.123456789+00:00"
    );

    // SQLite CHECK constraint rejects offsets outside -1439..=1439.
    for out_of_range in [-1440i32, 1440i32] {
        assert!(
            db.conn()
                .execute(
                    "INSERT INTO assets (public_id, captured_offset_minutes, created_at, updated_at)
                         VALUES (?1, ?2, ?3, ?3)",
                    params![format!("p-bad-{out_of_range}"), out_of_range, created],
                )
                .is_err()
        );
    }
}

#[test]
fn review_item1_rfc3339_rejects_over_9_fractional_digits_while_accepting_9_digit_bounds() {
    // 9-digit bounds succeed with exact nanosecond precision.
    assert_eq!(
        parse_rfc3339_utc_input("2262-04-11T23:47:16.854775807Z").unwrap(),
        i64::MAX
    );
    assert_eq!(
        parse_rfc3339_utc_input("1677-09-21T00:12:43.145224192Z").unwrap(),
        i64::MIN
    );
    assert_eq!(
        format_utc_ns(
            parse_rfc3339_utc_input("2026-01-01T00:00:00.123456789+09:00").unwrap()
        ),
        "2025-12-31T15:00:00.123456789+00:00"
    );

    // 10+ fractional digits must be rejected (no silent truncation or upper-bound bypass).
    for bad in [
        "2026-01-01T00:00:00.0000000009Z",
        "2262-04-11T23:47:16.8547758079Z",
        "2026-01-01T00:00:00.1234567899+09:00",
    ] {
        let err = parse_rfc3339_utc_input(bad).unwrap_err();
        assert!(
            err.to_string().contains("exceeding nanosecond precision"),
            "unexpected error for '{bad}': {err}"
        );
    }
}

#[test]
fn review_item2_capture_timestamp_rejects_spaces_and_signed_years_while_preserving_raw_text() {
    for bad in [
        "2026- 1-01T00:00:00",
        "2026-01-01T 1:02:03",
        "-001-01-01T00:00:00",
        "+026-01-01T00:00:00",
    ] {
        assert!(
            !is_valid_capture_timestamp(bad),
            "'{bad}' must not be accepted as a valid capture timestamp"
        );
        let ts = CaptureTimestamp {
            captured_at: Some(bad.to_string()),
            captured_subsec: None,
            captured_offset_minutes: Some(0),
        };
        // Original TEXT is preserved, while classification and UTC conversion exclude it.
        assert_eq!(ts.captured_at.as_deref(), Some(bad));
        assert_eq!(ts.local_classification_date(), None);
        assert_eq!(ts.to_utc_ns().unwrap(), None);
    }
}

#[test]
fn review_item3_leap_second_60_rejected_for_rfc3339_and_not_rolled_over_in_capture_utc() {

    // CLI / RFC 3339 inputs with second :60 (including year boundary) must error.
    for bad_rfc in [
        "2016-12-31T23:59:60Z",
        "2026-01-01T00:00:60Z",
        "2016-12-31T23:59:60.500+00:00",
    ] {
        let err = parse_rfc3339_utc_input(bad_rfc).unwrap_err();
        assert!(
            err.to_string().contains("leap second"),
            "unexpected error for '{bad_rfc}': {err}"
        );
    }

    // CaptureTimestamp with second :60 (including year boundary 2016-12-31T23:59:60)
    // preserves original TEXT and returns Ok(None) instead of rolling over to next minute/year.
    for leap_capture in ["2026-01-01T00:00:60", "2016-12-31T23:59:60"] {
        assert!(!is_valid_capture_timestamp(leap_capture));
        let ts = CaptureTimestamp {
            captured_at: Some(leap_capture.to_string()),
            captured_subsec: None,
            captured_offset_minutes: Some(0),
        };
        assert_eq!(ts.captured_at.as_deref(), Some(leap_capture));
        assert_eq!(ts.local_classification_date(), None);
        assert_eq!(ts.to_utc_ns().unwrap(), None);
    }
}

#[test]
fn utc_clock_conversion_rejects_out_of_range_instead_of_wrapping() {
    for ns in [i64::MIN, 0, i64::MAX] {
        assert_eq!(utc_ns(DateTime::from_timestamp_nanos(ns)).unwrap(), ns);
    }
    for year in [1600, 2300] {
        let timestamp = Utc.with_ymd_and_hms(year, 1, 1, 0, 0, 0).unwrap();
        assert!(matches!(utc_ns(timestamp), Err(DbError::InvalidInput(_))));
    }
}
