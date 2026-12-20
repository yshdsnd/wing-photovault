use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use crate::model::{CaptureTimeOrigin, ExtractedMetadata};

use super::native::{normalize_exif_datetime, parse_exif_offset_minutes_strict};

/// Hard upper bound on a single ExifTool JSON response (untrusted input safety bound).
const MAX_EXIFTOOL_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

fn resolve_exiftool_bin(exiftool_path: &str) -> &str {
    let trimmed = exiftool_path.trim();
    if trimmed.is_empty() {
        "exiftool"
    } else {
        trimmed
    }
}

/// Persistent ExifTool process using `-stay_open True -@ -` to avoid per-file process spawn overhead.
pub struct PersistentExifTool {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    seq: u64,
}

impl PersistentExifTool {
    pub fn spawn(exiftool_path: &str) -> std::io::Result<Self> {
        let bin = resolve_exiftool_bin(exiftool_path);

        let mut child = Command::new(bin)
            .args([
                "-stay_open",
                "True",
                "-@",
                "-",
                "-common_args",
                "-json",
                "-charset",
                "filename=UTF8",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| std::io::Error::other("failed to capture exiftool stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| std::io::Error::other("failed to capture exiftool stdout"))?;

        Ok(Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            seq: 0,
        })
    }

    pub fn extract(&mut self, path: &Path) -> Option<ExtractedMetadata> {
        let raw_str = path.to_str()?;
        // Reject paths containing newlines to prevent protocol injection into `-@ -` argfile stream.
        if raw_str.contains('\n') || raw_str.contains('\r') {
            return None;
        }

        // Guard against option injection without using `--` (which would swallow `-execute<seq>` in `-@ -` mode).
        let safe_path = if raw_str.starts_with('-') {
            format!("./{raw_str}")
        } else {
            raw_str.to_string()
        };

        self.seq = self.seq.wrapping_add(1);
        let marker = format!("{{ready{}}}", self.seq);

        writeln!(self.stdin, "{safe_path}").ok()?;
        writeln!(self.stdin, "-execute{}", self.seq).ok()?;
        self.stdin.flush().ok()?;

        let mut buf = Vec::new();
        let mut line = String::new();
        loop {
            line.clear();
            let n = self.stdout.read_line(&mut line).ok()?;
            if n == 0 {
                return None; // EOF: child exited unexpectedly
            }
            if line.trim_end_matches(&['\r', '\n'][..]) == marker {
                break;
            }
            if buf.len().saturating_add(line.len()) > MAX_EXIFTOOL_RESPONSE_BYTES {
                return None;
            }
            buf.extend_from_slice(line.as_bytes());
        }

        parse_exiftool_json(&buf, "exiftool-stay-open")
    }
}

impl Drop for PersistentExifTool {
    fn drop(&mut self) {
        let _ = writeln!(self.stdin, "-stay_open\nFalse");
        let _ = self.stdin.flush();
        let _ = self.child.wait();
    }
}

/// Fallback / reference extractor using one-shot ExifTool CLI (`exiftool -json`).
pub fn extract_exiftool(path: &Path, exiftool_path: &str) -> Option<ExtractedMetadata> {
    let bin = resolve_exiftool_bin(exiftool_path);

    let output = Command::new(bin)
        .args(["-json", "-charset", "filename=UTF8", "--"])
        .arg(path)
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    parse_exiftool_json(&output.stdout, "exiftool")
}

pub(super) fn parse_exiftool_json(bytes: &[u8], extractor_name: &str) -> Option<ExtractedMetadata> {
    let arr: Vec<serde_json::Value> = serde_json::from_slice(bytes).ok()?;
    let obj = arr.first()?.as_object()?;

    let get_str = |k: &str| {
        obj.get(k)
            .and_then(|v| match v {
                serde_json::Value::String(s) => Some(s.trim().to_string()),
                serde_json::Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
            .filter(|s| !s.is_empty())
    };
    let get_f64 = |k: &str| obj.get(k).and_then(value_to_f64);
    let get_i64 = |k: &str| {
        obj.get(k).and_then(|v| {
            v.as_i64()
                .or_else(|| value_to_f64(v).map(|f| f.round() as i64))
        })
    };

    let (captured_at, captured_subsec, captured_offset_minutes, capture_time_origin) =
        if let Some(dto) = get_str("DateTimeOriginal") {
            (
                Some(normalize_exif_datetime(&dto)),
                get_str("SubSecTimeOriginal"),
                get_str("OffsetTimeOriginal").and_then(|s| parse_exif_offset_minutes_strict(&s)),
                Some(CaptureTimeOrigin::Original),
            )
        } else if let Some(cd) = get_str("CreateDate") {
            // Never borrow OffsetTimeOriginal / SubSecTimeOriginal for fallback CreateDate.
            (
                Some(normalize_exif_datetime(&cd)),
                get_str("SubSecTimeDigitized"),
                get_str("OffsetTimeDigitized").and_then(|s| parse_exif_offset_minutes_strict(&s)),
                Some(CaptureTimeOrigin::Digitized),
            )
        } else if let Some(mcd) = get_str("MediaCreateDate") {
            (
                Some(normalize_exif_datetime(&mcd)),
                None,
                None,
                Some(CaptureTimeOrigin::MediaCreate),
            )
        } else {
            (None, None, None, None)
        };

    let (shutter_speed_s, shutter_speed_str) =
        parse_exiftool_shutter(obj.get("ExposureTime").or_else(|| obj.get("ShutterSpeed")));

    // Prefer LensModel, then LensID (decoded MakerNote name on EOS 20D/CRW), then Lens
    let lens_model_raw = get_str("LensModel")
        .or_else(|| get_str("LensID"))
        .or_else(|| get_str("Lens"))
        .filter(|s| !s.eq_ignore_ascii_case("Unknown") && !s.starts_with("Unknown ("));

    let duration_ms = obj.get("Duration").and_then(parse_duration_ms);

    Some(ExtractedMetadata {
        extractor: extractor_name.to_string(),
        captured_at,
        captured_subsec,
        captured_offset_minutes,
        capture_time_origin,
        camera_make: get_str("Make"),
        camera_model: get_str("Model"),
        camera_serial: get_str("SerialNumber").or_else(|| get_str("InternalSerialNumber")),
        lens_model_raw,
        lens_model: None,
        focal_length_mm: get_f64("FocalLength"),
        focal_length_35mm: get_f64("FocalLengthIn35mmFormat"),
        f_number: get_f64("FNumber"),
        shutter_speed_s,
        shutter_speed_str,
        iso: get_i64("ISO"),
        exposure_bias: get_f64("ExposureCompensation"),
        width: get_i64("ImageWidth"),
        height: get_i64("ImageHeight"),
        orientation: get_i64("Orientation"),
        gps_lat: get_f64("GPSLatitude"),
        gps_lon: get_f64("GPSLongitude"),
        duration_ms,
        fps: get_f64("VideoFrameRate"),
        raw_json: serde_json::to_string(obj).ok(),
    })
}

fn value_to_f64(v: &serde_json::Value) -> Option<f64> {
    if let Some(f) = v.as_f64() {
        return Some(f);
    }
    let s = v.as_str()?.trim();
    // Parse leading numeric token (e.g. "400.0 mm", "+0.33", "29.97")
    let token = s.split_whitespace().next()?;
    if let Some((num, den)) = token.split_once('/') {
        let n: f64 = num.parse().ok()?;
        let d: f64 = den.parse().ok()?;
        if d != 0.0 {
            return Some(n / d);
        }
    }
    token.parse::<f64>().ok()
}

fn parse_exiftool_shutter(val: Option<&serde_json::Value>) -> (Option<f64>, Option<String>) {
    let Some(v) = val else {
        return (None, None);
    };
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        let secs = value_to_f64(v);
        return (secs, Some(trimmed.to_string()));
    }
    if let Some(secs) = v.as_f64() {
        let label = if secs > 0.0 && secs < 1.0 {
            format!("1/{}", (1.0 / secs).round() as u64)
        } else {
            format!("{secs:.2}s")
        };
        return (Some(secs), Some(label));
    }
    (None, None)
}

fn parse_duration_ms(v: &serde_json::Value) -> Option<i64> {
    if let Some(secs) = v.as_f64() {
        return Some((secs * 1000.0).round() as i64);
    }
    let s = v.as_str()?.trim();
    // Format "12.34 s"
    if let Some(first) = s.split_whitespace().next() {
        if let Ok(secs) = first.parse::<f64>() {
            return Some((secs * 1000.0).round() as i64);
        }
    }
    // Format "H:MM:SS" or "MM:SS"
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() == 3 {
        let h: f64 = parts[0].parse().ok()?;
        let m: f64 = parts[1].parse().ok()?;
        let sec: f64 = parts[2].parse().ok()?;
        return Some(((h * 3600.0 + m * 60.0 + sec) * 1000.0).round() as i64);
    }
    None
}
