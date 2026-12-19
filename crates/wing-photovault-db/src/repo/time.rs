//! D3b: Catalog management timestamp (UTC Unix nanoseconds `i64`) and capture
//! timestamp (`captured_at` / `captured_subsec` local `TEXT` + signed `captured_offset_minutes`)
//! conversion and validation rules.
//!
//! Design contract: `docs/development/schema-v11.md` §管理日時 / §D3b, `docs/development/benchmarks/b6-timestamps.md`,
//! and `docs/development/benchmarks/b2-exif.md`.

use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, TimeZone, Timelike, Utc};
use serde::Serialize;
use serde_json::Value;

use crate::error::{DbError, DbResult};

/// Minimum allowed signed UTC offset in minutes (`-23:59`, matching `crates/wing-photovault-db/src/schema.sql`).
pub const OFFSET_MINUTES_MIN: i32 = -1439;

/// Maximum allowed signed UTC offset in minutes (`+23:59`, matching `crates/wing-photovault-db/src/schema.sql`).
pub const OFFSET_MINUTES_MAX: i32 = 1439;

/// Maximum fractional sub-second digit length (nanosecond precision).
pub const MAX_SUBSEC_DIGITS: usize = 9;

/// Identifies the exact table, column, and row where a timestamp/offset conversion failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TimeFieldLocation {
    pub table: String,
    pub column: String,
    pub row_id: String,
}

impl TimeFieldLocation {
    pub fn new(
        table: impl Into<String>,
        column: impl Into<String>,
        row_id: impl Into<String>,
    ) -> Self {
        Self {
            table: table.into(),
            column: column.into(),
            row_id: row_id.into(),
        }
    }

    fn format_error(&self, kind: &str, raw: &str, reason: &str) -> DbError {
        DbError::InvalidInput(format!(
            "invalid {kind} at {}.{} (row {}): '{}' — {}",
            self.table, self.column, self.row_id, raw, reason
        ))
    }
}

/// Camera-local capture timestamp components stored in `assets` / `content_metadata`.
///
/// - `captured_at` and `captured_subsec` remain local `TEXT` as recorded by the camera.
/// - `captured_offset_minutes` is `None` when unknown/unrecorded and `Some(0)` for explicit UTC (`+00:00`).
/// - Search and date classification ALWAYS use the camera-local `captured_at`, never shifted by offset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CaptureTimestamp {
    pub captured_at: Option<String>,
    pub captured_subsec: Option<String>,
    pub captured_offset_minutes: Option<i32>,
}

impl CaptureTimestamp {
    /// Return the camera-local calendar date (`YYYY-MM-DD`) for date classification/folder grouping.
    ///
    /// Never shifts across date boundaries regardless of `captured_offset_minutes`, and returns
    /// `None` for `NULL`, zero-date (`0000-00-00T00:00:00`), or non-calendar strings.
    pub fn local_classification_date(&self) -> Option<NaiveDate> {
        let raw = self.captured_at.as_deref()?;
        if !is_valid_capture_timestamp(raw) {
            return None;
        }
        NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S")
            .ok()
            .map(|dt| dt.date())
    }

    /// Return the camera-local calendar year for yearly statistics.
    pub fn local_classification_year(&self) -> Option<i32> {
        self.local_classification_date()
            .map(|d| chrono::Datelike::year(&d))
    }

    /// Compute the exact absolute UTC Unix nanosecond instant ONLY when BOTH `captured_at`
    /// is a valid calendar datetime AND `captured_offset_minutes` is explicitly known (`Some`).
    ///
    /// - Returns `Ok(None)` when `captured_at` is `None` / invalid (e.g. zero-date) OR
    ///   when `captured_offset_minutes` is `None` (unknown offset — NEVER assumes UTC or PC timezone).
    /// - Returns `Ok(Some(nanos))` when `captured_offset_minutes` is `Some(0)` (explicit UTC)
    ///   or any valid signed offset in `-1439..=1439`.
    pub fn to_utc_ns(&self) -> DbResult<Option<i64>> {
        let Some(raw) = self.captured_at.as_deref() else {
            return Ok(None);
        };
        if !is_valid_capture_timestamp(raw) {
            return Ok(None);
        }
        let Some(offset_minutes) = self.captured_offset_minutes else {
            return Ok(None);
        };
        validate_offset_minutes(offset_minutes, None)?;

        let naive = NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S").map_err(|e| {
            DbError::InvalidInput(format!("invalid captured_at '{raw}': {e}"))
        })?;
        if naive.nanosecond() >= 1_000_000_000 {
            return Ok(None);
        }

        let subsec_ns = match self.captured_subsec.as_deref() {
            None => 0u32,
            Some(s) => subsec_digits_to_nanos(s)?,
        };
        let naive_with_ns = naive
            .checked_add_signed(chrono::Duration::nanoseconds(i64::from(subsec_ns)))
            .ok_or_else(|| {
                DbError::InvalidInput(format!(
                    "captured_at '{raw}' + subsec '{:?}' overflowed NaiveDateTime",
                    self.captured_subsec
                ))
            })?;

        let offset_secs = offset_minutes * 60;
        let tz = FixedOffset::east_opt(offset_secs).ok_or_else(|| {
            DbError::InvalidInput(format!("offset_minutes {offset_minutes} out of FixedOffset range"))
        })?;
        let dt = tz
            .from_local_datetime(&naive_with_ns)
            .single()
            .ok_or_else(|| {
                DbError::InvalidInput(format!(
                    "failed to apply fixed offset {offset_minutes}m to '{raw}'"
                ))
            })?;

        let nanos = dt.with_timezone(&Utc).timestamp_nanos_opt().ok_or_else(|| {
            DbError::InvalidInput(format!(
                "captured_at '{raw}' (offset {offset_minutes}m) is outside signed 64-bit UTC nanosecond range"
            ))
        })?;
        Ok(Some(nanos))
    }
}

/// Return current UTC timestamp as signed 64-bit Unix nanoseconds for direct writes.
pub fn now_utc_ns() -> DbResult<i64> {
    Utc::now()
        .timestamp_nanos_opt()
        .ok_or_else(|| DbError::InvalidInput("current UTC timestamp out of i64 nanosecond range".into()))
}

/// Format a signed 64-bit UTC Unix nanosecond timestamp as canonical RFC 3339 (`+00:00`).
///
/// Preserves exact nanosecond precision with zero rounding across the full `i64::MIN..=i64::MAX` range.
pub fn format_utc_ns(nanos: i64) -> String {
    DateTime::<Utc>::from_timestamp_nanos(nanos).to_rfc3339()
}

fn check_rfc3339_fractional_precision(raw: &str) -> Result<(), String> {
    // Locate the time separator ('T', 't', or ' ') and inspect any fractional digits after '.'.
    let Some(t_pos) = raw.find(['T', 't', ' ']) else {
        return Ok(());
    };
    let time_and_tz = &raw[t_pos + 1..];
    let Some(dot_pos) = time_and_tz.find('.') else {
        return Ok(());
    };
    let after_dot = &time_and_tz[dot_pos + 1..];
    let frac_len = after_dot
        .bytes()
        .take_while(|b| b.is_ascii_digit())
        .count();
    if frac_len > MAX_SUBSEC_DIGITS {
        return Err(format!(
            "fractional seconds have {frac_len} digits, exceeding nanosecond precision (max {MAX_SUBSEC_DIGITS} digits)"
        ));
    }
    Ok(())
}

/// Strictly parse a v10 management timestamp (`TEXT`) into signed 64-bit UTC nanoseconds (`i64`).
///
/// Enforces the D1/B6/B10 lossless migration contract:
/// - Must be a valid RFC 3339 UTC timestamp with `+00:00` offset (rejects non-UTC offsets,
///   missing offsets, whitespace, and local timezone inference).
/// - Must not exceed nanosecond precision (<= 9 fractional digits) and must not use leap second `:60`.
/// - Must fit within `i64` Unix nanoseconds (rejects out-of-range years such as `< 1677` or `> 2262`).
/// - Must round-trip identically: `format_utc_ns(nanos) == raw` (rejects `Z`, trailing fractional
///   zeros, lowercase `t`, or any non-canonical representation that cannot be restored losslessly).
/// - On any violation, returns an error naming `loc.table`, `loc.column`, and `loc.row_id`.
pub fn parse_strict_v10_management_timestamp(raw: &str, loc: &TimeFieldLocation) -> DbResult<i64> {
    if raw.is_empty() {
        return Err(loc.format_error("management timestamp", raw, "empty string (use NULL for absent timestamps)"));
    }
    if raw.trim() != raw {
        return Err(loc.format_error("management timestamp", raw, "leading or trailing whitespace is not allowed"));
    }
    if let Err(reason) = check_rfc3339_fractional_precision(raw) {
        return Err(loc.format_error("management timestamp", raw, &reason));
    }

    let parsed = DateTime::parse_from_rfc3339(raw).map_err(|e| {
        loc.format_error(
            "management timestamp",
            raw,
            &format!("not a valid RFC 3339 timestamp with explicit offset ({e})"),
        )
    })?;

    if parsed.nanosecond() >= 1_000_000_000 {
        return Err(loc.format_error(
            "management timestamp",
            raw,
            "leap second (:60) cannot be represented unambiguously in Unix nanoseconds",
        ));
    }

    if parsed.offset().local_minus_utc() != 0 {
        return Err(loc.format_error(
            "management timestamp",
            raw,
            &format!(
                "non-UTC offset ({}) is not allowed for v10 management timestamps",
                parsed.offset()
            ),
        ));
    }

    let nanos = parsed.with_timezone(&Utc).timestamp_nanos_opt().ok_or_else(|| {
        loc.format_error(
            "management timestamp",
            raw,
            "timestamp is outside signed 64-bit Unix nanosecond range (~1677-09-21..2262-04-11)",
        )
    })?;

    let restored = format_utc_ns(nanos);
    if restored != raw {
        return Err(loc.format_error(
            "management timestamp",
            raw,
            &format!("non-canonical RFC 3339 representation (round-trips as '{restored}')"),
        ));
    }

    Ok(nanos)
}

/// Optional wrapper around `parse_strict_v10_management_timestamp` that preserves `None` (`NULL`).
pub fn parse_optional_v10_management_timestamp(
    raw: Option<&str>,
    loc: &TimeFieldLocation,
) -> DbResult<Option<i64>> {
    match raw {
        None => Ok(None),
        Some(s) => parse_strict_v10_management_timestamp(s, loc).map(Some),
    }
}

/// Parse a user/CLI RFC 3339 timestamp (accepting `Z`, `+00:00`, or any explicit offset)
/// into exact UTC `i64` nanoseconds.
///
/// Rejects missing offsets, fractional precision beyond 9 digits (no silent truncation),
/// leap second `:60` (no silent rollover to the next minute/day), and `i64` nanosecond overflow.
pub fn parse_rfc3339_utc_input(raw: &str) -> DbResult<i64> {
    if raw.is_empty() || raw.trim() != raw {
        return Err(DbError::InvalidInput(format!(
            "invalid RFC 3339 timestamp '{raw}': must be non-empty without surrounding whitespace"
        )));
    }
    if let Err(reason) = check_rfc3339_fractional_precision(raw) {
        return Err(DbError::InvalidInput(format!(
            "invalid RFC 3339 timestamp '{raw}': {reason}"
        )));
    }
    let parsed = DateTime::parse_from_rfc3339(raw).map_err(|e| {
        DbError::InvalidInput(format!(
            "invalid RFC 3339 timestamp '{raw}' (explicit timezone offset required): {e}"
        ))
    })?;
    if parsed.nanosecond() >= 1_000_000_000 {
        return Err(DbError::InvalidInput(format!(
            "invalid RFC 3339 timestamp '{raw}': leap second (:60) cannot be represented unambiguously in Unix nanoseconds"
        )));
    }
    parsed.with_timezone(&Utc).timestamp_nanos_opt().ok_or_else(|| {
        DbError::InvalidInput(format!(
            "RFC 3339 timestamp '{raw}' is outside signed 64-bit UTC nanosecond range"
        ))
    })
}

/// Return `true` iff `raw` is a strict 19-char camera-local ISO datetime (`YYYY-MM-DDTHH:MM:SS`)
/// where every non-separator character is an ASCII digit, year is non-zero (`!= 0000`),
/// seconds are `00..=59` (leap second `:60` is excluded from UTC conversion/calendar math while
/// preserving original TEXT), and the calendar date/time is valid.
pub fn is_valid_capture_timestamp(raw: &str) -> bool {
    if raw.len() != 19 || !raw.is_ascii() || raw.starts_with("0000") {
        return false;
    }
    let b = raw.as_bytes();
    if b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' {
        return false;
    }
    const DIGIT_POSITIONS: [usize; 14] = [0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18];
    if !DIGIT_POSITIONS.iter().all(|&i| b[i].is_ascii_digit()) {
        return false;
    }
    match NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S") {
        Ok(dt) => dt.nanosecond() < 1_000_000_000,
        Err(_) => false,
    }
}

/// Validate `captured_subsec` (`Option<&str>`): preserves `None` and leading zeros (`"07"` != `"7"`),
/// rejects empty string, whitespace, non-digits, and > 9 digits.
pub fn validate_capture_subsec(
    raw: Option<&str>,
    loc: &TimeFieldLocation,
) -> DbResult<Option<String>> {
    let Some(s) = raw else {
        return Ok(None);
    };
    if s.is_empty() {
        return Err(loc.format_error("captured_subsec", s, "empty string (use NULL instead)"));
    }
    if s.len() > MAX_SUBSEC_DIGITS {
        return Err(loc.format_error(
            "captured_subsec",
            s,
            &format!("exceeds maximum {MAX_SUBSEC_DIGITS} fractional digits"),
        ));
    }
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(loc.format_error("captured_subsec", s, "must contain ASCII digits only"));
    }
    Ok(Some(s.to_string()))
}

fn subsec_digits_to_nanos(digits: &str) -> DbResult<u32> {
    if digits.is_empty()
        || digits.len() > MAX_SUBSEC_DIGITS
        || !digits.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(DbError::InvalidInput(format!(
            "invalid captured_subsec '{digits}': expected 1..={MAX_SUBSEC_DIGITS} ASCII digits"
        )));
    }
    let mut padded = [b'0'; 9];
    padded[..digits.len()].copy_from_slice(digits.as_bytes());
    let s = std::str::from_utf8(&padded).expect("ASCII digits are valid UTF-8");
    let ns: u32 = s.parse().map_err(|e| {
        DbError::InvalidInput(format!("failed to parse subsec '{digits}': {e}"))
    })?;
    Ok(ns)
}

/// Validate that `offset_minutes` is within `-1439..=1439` (`crates/wing-photovault-db/src/schema.sql` CHECK constraint).
pub fn validate_offset_minutes(
    offset_minutes: i32,
    loc: Option<&TimeFieldLocation>,
) -> DbResult<i32> {
    if !(OFFSET_MINUTES_MIN..=OFFSET_MINUTES_MAX).contains(&offset_minutes) {
        let reason = format!(
            "offset_minutes {offset_minutes} out of allowed range {OFFSET_MINUTES_MIN}..={OFFSET_MINUTES_MAX}"
        );
        return Err(match loc {
            Some(l) => l.format_error("captured_offset_minutes", &offset_minutes.to_string(), &reason),
            None => DbError::InvalidInput(reason),
        });
    }
    Ok(offset_minutes)
}

/// Parse an EXIF `OffsetTimeOriginal` string (`±HH:MM`) into signed minutes (`-1439..=1439`).
///
/// - `"+00:00"` -> `Ok(0)` (explicit UTC; distinct from `None` unknown).
/// - `"-00:00"` is rejected (RFC 3339 / ISO-8601 convention for unknown local offset, not UTC).
/// - Rejects blank EXIF placeholders (`"   :  "`), missing colon (`"+0900"`), `"Z"`, hours > 23,
///   minutes >= 60, and leading/trailing whitespace.
pub fn parse_exif_offset_minutes(raw: &str, loc: &TimeFieldLocation) -> DbResult<i32> {
    if raw.trim() != raw {
        return Err(loc.format_error(
            "EXIF offset",
            raw,
            "leading or trailing whitespace is not allowed",
        ));
    }
    let b = raw.as_bytes();
    if b.len() != 6
        || !matches!(b[0], b'+' | b'-')
        || b[3] != b':'
        || !b[1].is_ascii_digit()
        || !b[2].is_ascii_digit()
        || !b[4].is_ascii_digit()
        || !b[5].is_ascii_digit()
    {
        return Err(loc.format_error(
            "EXIF offset",
            raw,
            "expected strict ±HH:MM format (e.g. '+09:00', '-05:00', '+00:00')",
        ));
    }
    let hours = i32::from((b[1] - b'0') * 10 + (b[2] - b'0'));
    let mins = i32::from((b[4] - b'0') * 10 + (b[5] - b'0'));
    if hours > 23 || mins >= 60 {
        return Err(loc.format_error(
            "EXIF offset",
            raw,
            &format!("hours ({hours:02}) must be 00..=23 and minutes ({mins:02}) must be 00..=59"),
        ));
    }
    if b[0] == b'-' && hours == 0 && mins == 0 {
        return Err(loc.format_error(
            "EXIF offset",
            raw,
            "'-00:00' denotes unknown offset rather than explicit UTC (use NULL or '+00:00')",
        ));
    }
    let total = hours * 60 + mins;
    let signed = if b[0] == b'-' { -total } else { total };
    validate_offset_minutes(signed, Some(loc))
}

/// Format signed offset minutes (`-1439..=1439`) back to strict EXIF `±HH:MM` (`0` -> `"+00:00"`).
pub fn format_offset_minutes(offset_minutes: i32) -> DbResult<String> {
    validate_offset_minutes(offset_minutes, None)?;
    let sign = if offset_minutes < 0 { '-' } else { '+' };
    let abs = offset_minutes.abs();
    let hours = abs / 60;
    let mins = abs % 60;
    Ok(format!("{sign}{hours:02}:{mins:02}"))
}

/// Extract `OffsetTimeOriginal` from EXIF `raw_json` ONLY when `DateTimeOriginal` and
/// `SubSecTimeOriginal` match `(captured_at, captured_subsec)` (including leading zeros).
///
/// - Never borrows `OffsetTimeOriginal` for a mismatched or non-`DateTimeOriginal` timestamp.
/// - Returns `Ok(None)` when `OffsetTimeOriginal` is absent/null or tags do not match.
/// - Returns `Err` with target location if `DateTimeOriginal`+`SubSecTimeOriginal` match
///   AND `OffsetTimeOriginal` is present with a malformed value.
pub fn extract_matching_exif_offset(
    raw_json: &Value,
    captured_at: Option<&str>,
    captured_subsec: Option<&str>,
    loc: &TimeFieldLocation,
) -> DbResult<Option<i32>> {
    let Some(date) = captured_at else {
        return Ok(None);
    };
    if !is_valid_capture_timestamp(date) {
        return Ok(None);
    }
    let Some(dto_raw) = raw_json.get("DateTimeOriginal").and_then(Value::as_str) else {
        return Ok(None);
    };
    let Ok(dto) = NaiveDateTime::parse_from_str(dto_raw, "%Y:%m:%d %H:%M:%S") else {
        return Ok(None);
    };
    if dto.format("%Y-%m-%dT%H:%M:%S").to_string() != date {
        return Ok(None);
    }

    // Match SubSecTimeOriginal strictly (e.g. JSON number 7 -> "7", never equals "07").
    let json_subsec: Option<String> = match raw_json.get("SubSecTimeOriginal") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
            Some(s.clone())
        }
        Some(v) => match v.as_u64() {
            Some(n) => Some(n.to_string()),
            None => return Ok(None),
        },
    };
    if json_subsec.as_deref() != captured_subsec {
        return Ok(None);
    }

    match raw_json.get("OffsetTimeOriginal") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => parse_exif_offset_minutes(s, loc).map(Some),
        Some(other) => Err(loc.format_error(
            "EXIF OffsetTimeOriginal",
            &other.to_string(),
            "expected string in ±HH:MM format",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::CatalogStore;
    use rusqlite::params;
    use serde_json::json;

    #[test]
    fn management_timestamp_roundtrip_extremes_precision_and_null() {
        let loc = TimeFieldLocation::new("files", "last_verified_at", "42");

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
            let reparsed = parse_strict_v10_management_timestamp(&formatted, &loc).unwrap();
            assert_eq!(reparsed, nanos, "roundtrip mismatch for {nanos} ({formatted})");
            assert_eq!(format_utc_ns(reparsed), formatted);
        }

        // Exact string check on sub-microsecond nanosecond precision (B6 requirement).
        let exact = "2026-12-13T10:20:30.123456789+00:00";
        let ns = parse_strict_v10_management_timestamp(exact, &loc).unwrap();
        assert_eq!(format_utc_ns(ns), exact);

        // NULL is preserved as None (never converted to 0).
        assert_eq!(
            parse_optional_v10_management_timestamp(None, &loc).unwrap(),
            None
        );

        // CLI/user RFC 3339 input accepts Z and explicit offsets and converts to exact UTC ns.
        assert_eq!(
            parse_rfc3339_utc_input("2026-12-15T09:00:00+09:00").unwrap(),
            parse_rfc3339_utc_input("2026-12-15T00:00:00Z").unwrap()
        );
    }

    #[test]
    fn management_timestamp_rejects_out_of_range_non_utc_and_non_canonical_with_location() {
        let loc = TimeFieldLocation::new("operation_journal", "updated_at", "9001");

        let bad_cases = [
            ("", "empty string"),
            (" 2026-12-13T10:20:30+00:00 ", "whitespace"),
            ("2026-12-13T10:20:30", "not a valid RFC 3339"),
            ("2026-12-13 10:20:30+00:00", "non-canonical"),
            ("2026-12-13T10:20:30Z", "non-canonical"),
            ("2026-12-13T10:20:30.1+00:00", "non-canonical"),
            ("2026-12-13T10:20:30.1000+00:00", "non-canonical"),
            ("2026-12-13T19:20:30+09:00", "non-UTC offset"),
            ("2026-12-13T05:20:30-05:00", "non-UTC offset"),
            ("1677-09-21T00:12:43.145224191+00:00", "outside signed 64-bit"),
            ("2262-04-11T23:47:16.854775808+00:00", "outside signed 64-bit"),
            ("9999-12-31T23:59:59+00:00", "outside signed 64-bit"),
            ("not-a-timestamp", "not a valid RFC 3339"),
        ];

        for (raw, expected_reason) in bad_cases {
            let err = parse_strict_v10_management_timestamp(raw, &loc).unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains("operation_journal.updated_at")
                    && msg.contains("row 9001")
                    && msg.contains(expected_reason),
                "unexpected error for '{raw}': {msg}"
            );
        }

        // User input parser also rejects missing offset and out-of-range years.
        assert!(parse_rfc3339_utc_input("2026-12-15T10:00:00").is_err());
        assert!(parse_rfc3339_utc_input("2263-01-01T00:00:00Z").is_err());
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
        let db = CatalogStore::create_in_memory().unwrap();
        let created = parse_strict_v10_management_timestamp(
            "2026-12-13T10:20:30.123456789+00:00",
            &TimeFieldLocation::new("assets", "created_at", "1"),
        )
        .unwrap();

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
        let loc = TimeFieldLocation::new("files", "created_at", "123");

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
        let err_v10 =
            parse_strict_v10_management_timestamp("2016-12-31T23:59:60+00:00", &loc).unwrap_err();
        assert!(
            err_v10.to_string().contains("files.created_at")
                && err_v10.to_string().contains("leap second"),
            "unexpected v10 leap second error: {err_v10}"
        );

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
}
