//! Read-only file health & corruption diagnostics shared by `wingpv find --diagnose`
//! and `wingpv conflict --diagnose`.
//! Strictly `#![forbid(unsafe_code)]`, 32-bit safe (`u64` offsets/sizes), and bounded
//! against malformed/untrusted inputs.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde::Serialize;

use crate::hashing::hash_file;
use crate::metadata::extract_native;
use crate::model::HashAlgorithm;

const HEAD_SAMPLE_BYTES: usize = 64 * 1024;
const TAIL_SAMPLE_BYTES: usize = 4 * 1024;
const ZERO_CHECK_BYTES: usize = 4 * 1024;
const MAX_ISOBMFF_BOXES: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileHealthVerdict {
    Ok,
    Corrupt,
    HashMismatch,
    Missing,
    Offline,
    Unreadable,
    Warning,
}

impl FileHealthVerdict {
    pub fn as_badge(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Corrupt => "CORRUPT",
            Self::HashMismatch => "HASH MISMATCH",
            Self::Missing => "MISSING",
            Self::Offline => "OFFLINE",
            Self::Unreadable => "UNREADABLE",
            Self::Warning => "WARNING",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct FileDiagnosticReport {
    pub verdict: FileHealthVerdict,
    pub exists: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_matches: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hash_matches: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format_ok: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exif_ok: Option<bool>,
    pub zero_filled_head: bool,
    pub zero_filled_tail: bool,
    pub issues: Vec<String>,
}

/// Inspect a single file on disk (strictly read-only) for zero-fill corruption,
/// container/magic/structure integrity, EXIF readability, and optional hash verification.
pub fn diagnose_file_on_disk(
    path: &Path,
    expected_size: Option<u64>,
    expected_hash: Option<(HashAlgorithm, &str)>,
    verify_hash: bool,
) -> FileDiagnosticReport {
    let mut issues = Vec::new();

    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return FileDiagnosticReport {
                verdict: FileHealthVerdict::Missing,
                exists: false,
                disk_bytes: None,
                size_matches: expected_size.map(|_| false),
                hash_matches: None,
                actual_hash: None,
                format_ok: None,
                exif_ok: None,
                zero_filled_head: false,
                zero_filled_tail: false,
                issues: vec!["file does not exist on disk".to_string()],
            };
        }
        Err(err) => {
            return FileDiagnosticReport {
                verdict: FileHealthVerdict::Unreadable,
                exists: false,
                disk_bytes: None,
                size_matches: None,
                hash_matches: None,
                actual_hash: None,
                format_ok: None,
                exif_ok: None,
                zero_filled_head: false,
                zero_filled_tail: false,
                issues: vec![format!("failed to stat file: {err}")],
            };
        }
    };

    if meta.file_type().is_symlink() || !meta.is_file() {
        return FileDiagnosticReport {
            verdict: FileHealthVerdict::Unreadable,
            exists: true,
            disk_bytes: Some(meta.len()),
            size_matches: None,
            hash_matches: None,
            actual_hash: None,
            format_ok: None,
            exif_ok: None,
            zero_filled_head: false,
            zero_filled_tail: false,
            issues: vec!["path is a symlink or non-regular file".to_string()],
        };
    }

    let disk_bytes = meta.len();
    let size_matches = expected_size.map(|e| e == disk_bytes);
    if let (Some(exp), Some(false)) = (expected_size, size_matches) {
        issues.push(format!(
            "size mismatch: disk={disk_bytes} bytes vs catalog={exp} bytes"
        ));
    }

    if disk_bytes == 0 {
        issues.push("file is 0 bytes (empty/truncated)".to_string());
        return FileDiagnosticReport {
            verdict: FileHealthVerdict::Corrupt,
            exists: true,
            disk_bytes: Some(0),
            size_matches,
            hash_matches: None,
            actual_hash: None,
            format_ok: Some(false),
            exif_ok: Some(false),
            zero_filled_head: true,
            zero_filled_tail: true,
            issues,
        };
    }

    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(err) => {
            issues.push(format!("failed to open file: {err}"));
            return FileDiagnosticReport {
                verdict: FileHealthVerdict::Unreadable,
                exists: true,
                disk_bytes: Some(disk_bytes),
                size_matches,
                hash_matches: None,
                actual_hash: None,
                format_ok: None,
                exif_ok: None,
                zero_filled_head: false,
                zero_filled_tail: false,
                issues,
            };
        }
    };

    // Read head sample
    let head_len = (disk_bytes as usize).min(HEAD_SAMPLE_BYTES);
    let mut head = vec![0u8; head_len];
    if let Err(err) = file.read_exact(&mut head) {
        issues.push(format!("failed to read file header: {err}"));
        return FileDiagnosticReport {
            verdict: FileHealthVerdict::Unreadable,
            exists: true,
            disk_bytes: Some(disk_bytes),
            size_matches,
            hash_matches: None,
            actual_hash: None,
            format_ok: Some(false),
            exif_ok: None,
            zero_filled_head: false,
            zero_filled_tail: false,
            issues,
        };
    }

    // Read tail sample
    let tail_len = (disk_bytes as usize).min(TAIL_SAMPLE_BYTES);
    let tail = if disk_bytes <= HEAD_SAMPLE_BYTES as u64 {
        head[head.len().saturating_sub(tail_len)..].to_vec()
    } else {
        let mut buf = vec![0u8; tail_len];
        if file
            .seek(SeekFrom::Start(disk_bytes - tail_len as u64))
            .is_ok()
            && file.read_exact(&mut buf).is_ok()
        {
            buf
        } else {
            Vec::new()
        }
    };

    let head_zero_slice = &head[..head.len().min(ZERO_CHECK_BYTES)];
    let zero_filled_head =
        !head_zero_slice.is_empty() && head_zero_slice.iter().all(|&b| b == 0);
    let zero_filled_tail =
        tail.len() >= ZERO_CHECK_BYTES && tail.iter().all(|&b| b == 0);

    if zero_filled_head {
        issues.push(format!(
            "first {} bytes are all-zero (0x00) — severe header/zero-fill corruption",
            head_zero_slice.len()
        ));
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    let format_ok = check_format_structure(&ext, &head, &tail, disk_bytes, &mut file, &mut issues);

    // EXIF check for image/RAW formats
    let is_exif_candidate = matches!(
        ext.as_str(),
        "jpg" | "jpeg" | "cr2" | "cr3" | "tif" | "tiff" | "dng" | "nef" | "arw" | "heic" | "heif" | "hif"
    );
    let exif_ok = if is_exif_candidate {
        match extract_native(path, &ext) {
            Some(m) => {
                let has_any = m.captured_at.is_some()
                    || m.camera_model.is_some()
                    || m.width.is_some()
                    || m.height.is_some();
                if !has_any {
                    issues.push("EXIF/metadata block empty or unreadable by native parser".to_string());
                }
                Some(has_any)
            }
            None => {
                issues.push("no EXIF/metadata found by native parser".to_string());
                Some(false)
            }
        }
    } else {
        None
    };

    // Optional full-file hash verification against catalog
    let mut hash_matches = None;
    let mut actual_hash = None;
    if verify_hash {
        if let Some((algo, exp_hex)) = expected_hash {
            if !exp_hex.is_empty() {
                match hash_file(path, algo, false) {
                    Ok(h) => {
                        let matched = h.hash_hex.eq_ignore_ascii_case(exp_hex);
                        if !matched {
                            issues.push(format!(
                                "{} hash mismatch: disk={} vs catalog={}",
                                algo.as_str(),
                                &h.hash_hex[..h.hash_hex.len().min(16)],
                                &exp_hex[..exp_hex.len().min(16)]
                            ));
                        }
                        hash_matches = Some(matched);
                        actual_hash = Some(h.hash_hex);
                    }
                    Err(err) => {
                        issues.push(format!("failed to hash file: {err}"));
                        hash_matches = Some(false);
                    }
                }
            }
        }
    }

    let verdict = if zero_filled_head || format_ok == Some(false) {
        FileHealthVerdict::Corrupt
    } else if hash_matches == Some(false) || size_matches == Some(false) {
        FileHealthVerdict::HashMismatch
    } else if zero_filled_tail || exif_ok == Some(false) {
        FileHealthVerdict::Warning
    } else {
        FileHealthVerdict::Ok
    };

    FileDiagnosticReport {
        verdict,
        exists: true,
        disk_bytes: Some(disk_bytes),
        size_matches,
        hash_matches,
        actual_hash,
        format_ok,
        exif_ok,
        zero_filled_head,
        zero_filled_tail,
        issues,
    }
}

fn check_format_structure(
    ext: &str,
    head: &[u8],
    tail: &[u8],
    disk_bytes: u64,
    file: &mut File,
    issues: &mut Vec<String>,
) -> Option<bool> {
    match ext {
        "jpg" | "jpeg" => {
            let mut ok = true;
            if head.len() < 4 || head[0] != 0xFF || head[1] != 0xD8 {
                issues.push("JPEG SOI magic mismatch (expected FF D8)".to_string());
                ok = false;
            }
            // Allow harmless trailing NUL padding after FF D9 within last 64 bytes
            let search_window = &tail[tail.len().saturating_sub(64)..];
            let has_eoi = search_window.windows(2).any(|w| w == [0xFF, 0xD9]);
            if !has_eoi {
                issues.push("JPEG missing EOI marker (FF D9) near EOF — possibly truncated".to_string());
                ok = false;
            }
            Some(ok)
        }
        "cr2" => {
            let mut ok = true;
            if head.len() < 16 {
                issues.push("CR2 file too small (< 16 bytes)".to_string());
                return Some(false);
            }
            let le = &head[0..4] == b"II*\0";
            let be = &head[0..4] == b"MM\0*";
            if !le && !be {
                issues.push("CR2/TIFF header magic mismatch (expected II*\\0 or MM\\0*)".to_string());
                ok = false;
            }
            if &head[8..10] != b"CR" || head[10] != 2 {
                issues.push("CR2 signature mismatch at bytes 8..11 (expected 'CR\\x02')".to_string());
                ok = false;
            }
            if le || be {
                let ifd0_off = if le {
                    u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as u64
                } else {
                    u32::from_be_bytes([head[4], head[5], head[6], head[7]]) as u64
                };
                if ifd0_off < 8 || ifd0_off >= disk_bytes {
                    issues.push(format!(
                        "CR2 IFD0 offset ({ifd0_off}) out of file bounds ({disk_bytes} bytes)"
                    ));
                    ok = false;
                }
            }
            Some(ok)
        }
        "tif" | "tiff" | "dng" | "nef" | "arw" | "orf" | "rw2" | "pef" | "srw" => {
            if head.len() < 8 {
                issues.push("TIFF/RAW file too small (< 8 bytes)".to_string());
                return Some(false);
            }
            let valid_magic = &head[0..4] == b"II*\0"
                || &head[0..4] == b"MM\0*"
                || &head[0..4] == b"II+\0"
                || &head[0..4] == b"MM\0+"
                || &head[0..4] == b"IIU\0"
                || &head[0..4] == b"IIRO";
            if !valid_magic {
                issues.push("TIFF/RAW header magic mismatch".to_string());
                return Some(false);
            }
            Some(true)
        }
        "cr3" | "mp4" | "mov" | "m4v" | "heic" | "heif" | "hif" => {
            if head.len() < 12 || &head[4..8] != b"ftyp" {
                issues.push("ISO BMFF container missing 'ftyp' box at offset 4".to_string());
                return Some(false);
            }
            // Walk top-level boxes (bounded) to ensure container structure reaches EOF cleanly
            let mut offset: u64 = 0;
            let mut boxes = 0usize;
            let mut hdr = [0u8; 16];
            while offset < disk_bytes && boxes < MAX_ISOBMFF_BOXES {
                if disk_bytes - offset < 8 {
                    issues.push(format!(
                        "ISO BMFF truncated trailing box header at offset {offset}"
                    ));
                    return Some(false);
                }
                if file.seek(SeekFrom::Start(offset)).is_err() {
                    issues.push(format!("failed to seek ISO BMFF box at offset {offset}"));
                    return Some(false);
                }
                let to_read = ((disk_bytes - offset) as usize).min(16);
                if file.read_exact(&mut hdr[..to_read]).is_err() {
                    issues.push(format!("failed to read ISO BMFF box at offset {offset}"));
                    return Some(false);
                }
                let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
                let box_size = if size32 == 0 {
                    // Box extends to EOF
                    disk_bytes - offset
                } else if size32 == 1 {
                    if to_read < 16 {
                        issues.push(format!(
                            "ISO BMFF 64-bit box header truncated at offset {offset}"
                        ));
                        return Some(false);
                    }
                    u64::from_be_bytes([
                        hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
                    ])
                } else {
                    size32
                };
                if box_size < 8 {
                    issues.push(format!(
                        "ISO BMFF invalid box size ({box_size}) at offset {offset}"
                    ));
                    return Some(false);
                }
                let Some(next) = offset.checked_add(box_size) else {
                    issues.push(format!("ISO BMFF box size overflow at offset {offset}"));
                    return Some(false);
                };
                if next > disk_bytes {
                    issues.push(format!(
                        "ISO BMFF box at offset {offset} extends past EOF ({next} > {disk_bytes})"
                    ));
                    return Some(false);
                }
                offset = next;
                boxes += 1;
            }
            Some(true)
        }
        "png" => {
            const PNG_SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
            let mut ok = true;
            if head.len() < 8 || head[..8] != PNG_SIG {
                issues.push("PNG signature mismatch".to_string());
                ok = false;
            }
            if !tail.windows(4).any(|w| w == b"IEND") {
                issues.push("PNG missing IEND chunk near EOF".to_string());
                ok = false;
            }
            Some(ok)
        }
        _ => None,
    }
}

/// Stream two files in 64 KiB chunks and return the byte offset of the first differing byte
/// (or `Some(min_len)` if one file is a prefix of the other, `None` if byte-for-byte identical).
pub fn first_diff_offset(path_a: &Path, path_b: &Path) -> std::io::Result<Option<u64>> {
    first_diff_offset_bounded(path_a, path_b, u64::MAX)
}

/// Find the first byte offset where two files differ, scanning at most `max_bytes` bytes
/// so large media files on slow HDD/NAS links never stall diagnostics.
pub fn first_diff_offset_bounded(
    path_a: &Path,
    path_b: &Path,
    max_bytes: u64,
) -> std::io::Result<Option<u64>> {
    let mut fa = File::open(path_a)?;
    let mut fb = File::open(path_b)?;
    let mut buf_a = vec![0u8; 64 * 1024];
    let mut buf_b = vec![0u8; 64 * 1024];
    let mut offset: u64 = 0;

    while offset < max_bytes {
        let cap = ((max_bytes - offset) as usize).min(buf_a.len());
        let na = fa.read(&mut buf_a[..cap])?;
        let nb = fb.read(&mut buf_b[..cap])?;
        let common = na.min(nb);
        for i in 0..common {
            if buf_a[i] != buf_b[i] {
                return Ok(Some(offset + i as u64));
            }
        }
        if na != nb {
            return Ok(Some(offset + common as u64));
        }
        if na == 0 {
            return Ok(None);
        }
        offset += common as u64;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn diagnoses_zero_filled_and_truncated_files_and_valid_containers() {
        let dir = tempdir().unwrap();

        // 1. All-zero CR2 (classic bit-rot / failed copy)
        let zero_cr2 = dir.path().join("broken.cr2");
        fs::write(&zero_cr2, vec![0u8; 8192]).unwrap();
        let rep = diagnose_file_on_disk(&zero_cr2, Some(8192), None, false);
        assert_eq!(rep.verdict, FileHealthVerdict::Corrupt);
        assert!(rep.zero_filled_head);
        assert_eq!(rep.format_ok, Some(false));

        // 2. Truncated JPEG (missing FF D9)
        let trunc_jpg = dir.path().join("trunc.jpg");
        fs::write(&trunc_jpg, [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46]).unwrap();
        let rep2 = diagnose_file_on_disk(&trunc_jpg, None, None, false);
        assert_eq!(rep2.verdict, FileHealthVerdict::Corrupt);
        assert_eq!(rep2.format_ok, Some(false));

        // 3. Valid minimal CR3 (ftyp box)
        let valid_cr3 = dir.path().join("ok.cr3");
        let mut cr3_bytes = Vec::new();
        cr3_bytes.extend_from_slice(&16u32.to_be_bytes());
        cr3_bytes.extend_from_slice(b"ftypcrx \x00\x00\x00\x01");
        fs::write(&valid_cr3, &cr3_bytes).unwrap();
        let h = hash_file(&valid_cr3, HashAlgorithm::Blake3, false).unwrap();
        let rep3 = diagnose_file_on_disk(
            &valid_cr3,
            Some(cr3_bytes.len() as u64),
            Some((HashAlgorithm::Blake3, &h.hash_hex)),
            true,
        );
        assert_eq!(rep3.format_ok, Some(true));
        assert_eq!(rep3.hash_matches, Some(true));
        assert_eq!(rep3.size_matches, Some(true));

        // 4. Hash mismatch detection
        let rep_bad_hash = diagnose_file_on_disk(
            &valid_cr3,
            Some(cr3_bytes.len() as u64),
            Some((HashAlgorithm::Blake3, "0000000000000000")),
            true,
        );
        assert_eq!(rep_bad_hash.verdict, FileHealthVerdict::HashMismatch);
        assert_eq!(rep_bad_hash.hash_matches, Some(false));

        // 5. first_diff_offset
        let f1 = dir.path().join("a.bin");
        let f2 = dir.path().join("b.bin");
        fs::write(&f1, b"hello world!").unwrap();
        fs::write(&f2, b"hello World!").unwrap();
        assert_eq!(first_diff_offset(&f1, &f2).unwrap(), Some(6));
        assert_eq!(first_diff_offset(&f1, &f1).unwrap(), None);

        // 6. Valid minimal JPEG with EXIF APP1 block: diagnose must pass dotless extension
        //    to extract_native and report exif_ok=Some(true) and verdict=Ok.
        let exif_jpg = dir.path().join("exif_ok.jpg");
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II\x2A\x00"); // little-endian TIFF
        tiff.extend_from_slice(&8u32.to_le_bytes()); // IFD0 offset = 8
        tiff.extend_from_slice(&1u16.to_le_bytes()); // 1 IFD0 entry: Model (0x0110)
        tiff.extend_from_slice(&0x0110u16.to_le_bytes());
        tiff.extend_from_slice(&2u16.to_le_bytes()); // ASCII
        let model = b"Canon EOS R5m2\0";
        tiff.extend_from_slice(&(model.len() as u32).to_le_bytes());
        tiff.extend_from_slice(&26u32.to_le_bytes()); // value offset = 8 + 2 + 12 + 4 = 26
        tiff.extend_from_slice(&0u32.to_le_bytes()); // next IFD = 0
        tiff.extend_from_slice(model);

        let mut app1 = Vec::new();
        app1.extend_from_slice(b"Exif\0\0");
        app1.extend_from_slice(&tiff);
        let app1_len = (app1.len() + 2) as u16;

        let mut jpg = Vec::new();
        jpg.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xE1]);
        jpg.extend_from_slice(&app1_len.to_be_bytes());
        jpg.extend_from_slice(&app1);
        jpg.extend_from_slice(&[0xFF, 0xD9]);
        fs::write(&exif_jpg, &jpg).unwrap();

        let h_jpg = hash_file(&exif_jpg, HashAlgorithm::Blake3, false).unwrap();
        let rep_exif = diagnose_file_on_disk(
            &exif_jpg,
            Some(jpg.len() as u64),
            Some((HashAlgorithm::Blake3, &h_jpg.hash_hex)),
            true,
        );
        assert_eq!(rep_exif.verdict, FileHealthVerdict::Ok, "issues={:?}", rep_exif.issues);
        assert_eq!(rep_exif.format_ok, Some(true));
        assert_eq!(rep_exif.exif_ok, Some(true));
        assert_eq!(rep_exif.hash_matches, Some(true));
    }
}
