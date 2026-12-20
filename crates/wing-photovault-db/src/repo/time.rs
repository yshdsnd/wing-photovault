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
    utc_ns(Utc::now())
}

fn utc_ns(timestamp: DateTime<Utc>) -> DbResult<i64> {
    timestamp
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
mod tests;
