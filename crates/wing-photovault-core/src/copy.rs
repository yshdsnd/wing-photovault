use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;
use sha2::Digest;

use crate::hashing::hash_file;
use crate::metadata::extract_native;
use crate::model::HashAlgorithm;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CopyStatus {
    WouldCopy,
    Copied,
    SkippedIdentical,
    ConflictDifferentContent,
    MissingSource,
    Failed,
}

#[derive(Debug, Clone, Serialize)]
pub struct VerifiedCopyResult {
    pub src_path: String,
    pub dst_path: String,
    pub byte_size: u64,
    pub status: CopyStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hash_hex: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Safely join a catalog-relative path onto `dest_root`, rejecting path traversal (`..`),
/// drive prefixes, empty paths, or control characters (Fail Closed).
pub fn safe_join_rel_path(dest_root: &Path, rel_path: &str, flat: bool) -> Result<PathBuf, String> {
    if rel_path.is_empty() || rel_path.chars().any(|c| c.is_control()) {
        return Err("invalid relative path: empty or contains control characters".into());
    }

    let mut segments: Vec<&str> = Vec::new();
    for seg in rel_path.split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." || seg.contains(':') {
            return Err(format!("unsafe relative path segment in '{rel_path}'"));
        }
        segments.push(seg);
    }

    if segments.is_empty() {
        return Err(format!("relative path has no filename segments: '{rel_path}'"));
    }

    let mut out = dest_root.to_path_buf();
    if flat {
        out.push(segments[segments.len() - 1]);
    } else {
        for seg in segments {
            out.push(seg);
        }
    }
    Ok(out)
}

/// Validate and normalize a custom prefix for `--unique-names` / `--name-prefix`.
/// Accepts 1..=32 safe ASCII characters (`A-Z`, `a-z`, `0-9`, `_`, `-`) and trims trailing `_`
/// so both `"WPV"` and `"WPV_"` yield `"WPV_<ASSETID>_<filename>"`.
pub fn sanitize_work_copy_prefix(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('_');
    if trimmed.is_empty() {
        return Err("invalid --name-prefix: cannot be empty".to_string());
    }
    if trimmed.len() > 32
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(format!(
            "invalid --name-prefix '{raw}': use 1..=32 ASCII letters, digits, '_', or '-'"
        ));
    }
    Ok(trimmed.to_string())
}

/// Format a collision-free working-copy filename that preserves RAW+JPEG+sidecar pairing
/// (including double sidecar extensions like `.CR3.xmp`) and enables 100% deterministic
/// reverse lookup by `link-derivatives` after external RAW development (with default prefix `"WPV"`):
/// - With `asset_id = Some(12345)`, prefix `"WPV"`, and `IMG_0001.CR3` -> `WPV_12345_IMG_0001.CR3`
/// - With `asset_id = Some(12345)`, prefix `"WPV"`, and `IMG_0001.CR3.xmp` -> `WPV_12345_IMG_0001.CR3.xmp`
/// - Without `asset_id` (orphan sidecar) -> `<PREFIX>F_<file_id>_<filename>`
///
/// If the filename already starts with the exact `<PREFIX>_<asset_id>_` prefix, it is not double-prefixed.
pub fn format_unique_work_copy_name_with_prefix(
    asset_id: Option<i64>,
    file_id: i64,
    original_file_name: &str,
    prefix: &str,
) -> String {
    let clean = prefix.trim().trim_end_matches('_');
    let clean = if clean.is_empty() { "WPV" } else { clean };
    if let Some(aid) = asset_id {
        let head_prefix = format!("{clean}_{aid}_");
        if original_file_name
            .get(..head_prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(&head_prefix))
        {
            original_file_name.to_string()
        } else {
            format!("{head_prefix}{original_file_name}")
        }
    } else {
        let head_prefix = format!("{clean}F_{file_id}_");
        if original_file_name
            .get(..head_prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(&head_prefix))
        {
            original_file_name.to_string()
        } else {
            format!("{head_prefix}{original_file_name}")
        }
    }
}

/// Convenience wrapper using the default `"WPV"` prefix.
pub fn format_unique_work_copy_name(
    asset_id: Option<i64>,
    file_id: i64,
    original_file_name: &str,
) -> String {
    format_unique_work_copy_name_with_prefix(asset_id, file_id, original_file_name, "WPV")
}

/// Rewrite the filename component of `rel_path` using [`format_unique_work_copy_name_with_prefix`]
/// while preserving any parent directory segments.
pub fn apply_unique_work_copy_rel_path_with_prefix(
    rel_path: &str,
    asset_id: Option<i64>,
    file_id: i64,
    prefix: &str,
) -> String {
    let normalized = rel_path.replace('\\', "/");
    if let Some((dir, fname)) = normalized.rsplit_once('/') {
        let unique = format_unique_work_copy_name_with_prefix(asset_id, file_id, fname, prefix);
        if dir.is_empty() {
            unique
        } else {
            format!("{dir}/{unique}")
        }
    } else {
        format_unique_work_copy_name_with_prefix(asset_id, file_id, &normalized, prefix)
    }
}

/// Convenience wrapper using the default `"WPV"` prefix.
pub fn apply_unique_work_copy_rel_path(
    rel_path: &str,
    asset_id: Option<i64>,
    file_id: i64,
) -> String {
    apply_unique_work_copy_rel_path_with_prefix(rel_path, asset_id, file_id, "WPV")
}

/// Extract the embedded `asset_id` from a `WPV_<ASSETID>...` filename or stem
/// (e.g. `WPV_12345_IMG_0001`, `WPV_12345_IMG_0001-Edit.jpg`, `WPV_12345.jpg`).
pub fn parse_wpv_asset_id_from_name(name_or_stem: &str) -> Option<i64> {
    let trimmed = name_or_stem.trim();
    let rest = trimmed
        .strip_prefix("WPV_")
        .or_else(|| trimmed.strip_prefix("wpv_"))
        .or_else(|| {
            if trimmed.len() >= 4 && trimmed[..4].eq_ignore_ascii_case("wpv_") {
                Some(&trimmed[4..])
            } else {
                None
            }
        })?;
    let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len == 0 {
        return None;
    }
    if let Some(&next) = rest.as_bytes().get(digits_len) {
        if !matches!(next, b'_' | b'-' | b'.') {
            return None;
        }
    }
    let id: i64 = rest[..digits_len].parse().ok()?;
    (id > 0).then_some(id)
}

/// Non-destructive, hash-verified file copy:
/// - Never mutates or deletes `src`.
/// - Never overwrites an existing `dst` with differing content (Fail Closed).
/// - Skips idempotently if `dst` already exists with identical content hash.
/// - In `dry_run` mode, performs zero directory creation and zero file writes.
/// - Copies via a sibling temporary file, calls `sync_all()`, re-verifies the written file's
///   size and content hash on disk, preserves `mtime` best-effort, then atomically renames.
pub fn verified_copy_file(
    src: &Path,
    dst: &Path,
    algo: HashAlgorithm,
    expected_hash_hex: Option<&str>,
    dry_run: bool,
) -> VerifiedCopyResult {
    let src_str = src.to_string_lossy().into_owned();
    let dst_str = dst.to_string_lossy().into_owned();

    let src_meta = match fs::metadata(src) {
        Ok(m) if m.is_file() => m,
        Ok(_) => {
            return VerifiedCopyResult {
                src_path: src_str,
                dst_path: dst_str,
                byte_size: 0,
                status: CopyStatus::MissingSource,
                hash_hex: None,
                detail: Some("source path is not a regular file".into()),
            };
        }
        Err(err) => {
            return VerifiedCopyResult {
                src_path: src_str,
                dst_path: dst_str,
                byte_size: 0,
                status: CopyStatus::MissingSource,
                hash_hex: None,
                detail: Some(err.to_string()),
            };
        }
    };
    let byte_size = src_meta.len();
    let src_mtime = src_meta.modified().ok();

    // Check existing destination (idempotent skip if identical; Fail Closed if differing)
    if dst.exists() {
        if let (Ok(cs), Ok(cd)) = (fs::canonicalize(src), fs::canonicalize(dst)) {
            if cs == cd {
                if let Some(exp) = expected_hash_hex {
                    match hash_file(src, algo, false) {
                        Ok(actual) if actual.hash_hex.eq_ignore_ascii_case(exp) => {}
                        Ok(actual) => {
                            return VerifiedCopyResult {
                                src_path: src_str,
                                dst_path: dst_str,
                                byte_size,
                                status: CopyStatus::Failed,
                                hash_hex: None,
                                detail: Some(format!(
                                    "source content hash mismatch vs catalog (expected {}, got {})",
                                    &exp[..exp.len().min(12)],
                                    &actual.hash_hex[..actual.hash_hex.len().min(12)]
                                )),
                            };
                        }
                        Err(err) => {
                            return VerifiedCopyResult {
                                src_path: src_str,
                                dst_path: dst_str,
                                byte_size,
                                status: CopyStatus::Failed,
                                hash_hex: None,
                                detail: Some(format!("failed to hash source before skip check: {err}")),
                            };
                        }
                    }
                }
                return VerifiedCopyResult {
                    src_path: src_str,
                    dst_path: dst_str,
                    byte_size,
                    status: CopyStatus::SkippedIdentical,
                    hash_hex: expected_hash_hex.map(str::to_string),
                    detail: Some("source and destination refer to the same file".into()),
                };
            }
        }
        // Fast path: if existing destination has a different byte size, it cannot be identical
        if let Ok(dm) = fs::metadata(dst) {
            if dm.is_file() && dm.len() != byte_size {
                return VerifiedCopyResult {
                    src_path: src_str,
                    dst_path: dst_str,
                    byte_size,
                    status: CopyStatus::ConflictDifferentContent,
                    hash_hex: None,
                    detail: Some(describe_conflict_diff(
                        src,
                        dst,
                        "destination exists with different size/content (refusing overwrite)",
                    )),
                };
            }
        }
        let src_hash = hash_file(src, algo, false);
        let dst_hash = hash_file(dst, algo, false);
        return match (src_hash, dst_hash) {
            (Ok(src_actual), Ok(dst_actual))
                if src_actual
                    .hash_hex
                    .eq_ignore_ascii_case(&dst_actual.hash_hex) =>
            {
                if let Some(exp) = expected_hash_hex {
                    if !src_actual.hash_hex.eq_ignore_ascii_case(exp) {
                        return VerifiedCopyResult {
                            src_path: src_str,
                            dst_path: dst_str,
                            byte_size,
                            status: CopyStatus::Failed,
                            hash_hex: None,
                            detail: Some(format!(
                                "source and destination content hash mismatch vs catalog (expected {}, got {}); rescan required",
                                &exp[..exp.len().min(12)],
                                &src_actual.hash_hex[..src_actual.hash_hex.len().min(12)]
                            )),
                        };
                    }
                }
                VerifiedCopyResult {
                    src_path: src_str,
                    dst_path: dst_str,
                    byte_size,
                    status: CopyStatus::SkippedIdentical,
                    hash_hex: Some(dst_actual.hash_hex),
                    detail: None,
                }
            }
            (Ok(_), Ok(_)) => VerifiedCopyResult {
                src_path: src_str,
                dst_path: dst_str,
                byte_size,
                status: CopyStatus::ConflictDifferentContent,
                hash_hex: None,
                detail: Some(describe_conflict_diff(
                    src,
                    dst,
                    "destination exists with different content (refusing overwrite)",
                )),
            },
            (Err(err), _) => VerifiedCopyResult {
                src_path: src_str,
                dst_path: dst_str,
                byte_size,
                status: CopyStatus::Failed,
                hash_hex: None,
                detail: Some(format!("failed to hash source before skip check: {err}")),
            },
            (_, Err(err)) => VerifiedCopyResult {
                src_path: src_str,
                dst_path: dst_str,
                byte_size,
                status: CopyStatus::Failed,
                hash_hex: None,
                detail: Some(format!("failed to hash existing destination: {err}")),
            },
        };
    }

    if dry_run {
        return VerifiedCopyResult {
            src_path: src_str,
            dst_path: dst_str,
            byte_size,
            status: CopyStatus::WouldCopy,
            hash_hex: expected_hash_hex.map(str::to_string),
            detail: None,
        };
    }

    let Some(parent) = dst.parent() else {
        return VerifiedCopyResult {
            src_path: src_str,
            dst_path: dst_str,
            byte_size,
            status: CopyStatus::Failed,
            hash_hex: None,
            detail: Some("destination path has no parent directory".into()),
        };
    };

    if let Err(err) = fs::create_dir_all(parent) {
        return VerifiedCopyResult {
            src_path: src_str,
            dst_path: dst_str,
            byte_size,
            status: CopyStatus::Failed,
            hash_hex: None,
            detail: Some(format!("failed to create destination directory: {err}")),
        };
    }

    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".wingpv-copy-{}-{seq}.tmp", std::process::id());
    let tmp_path = parent.join(tmp_name);

    let copy_outcome = (|| -> Result<String, String> {
        let mut reader = File::open(src).map_err(|e| format!("open source failed: {e}"))?;
        let mut writer = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|e| format!("create temp file failed: {e}"))?;

        let mut buf = vec![0u8; 1024 * 1024];
        let mut written: u64 = 0;

        let streamed_hash = match algo {
            HashAlgorithm::Blake3 => {
                let mut hasher = blake3::Hasher::new();
                loop {
                    let n = reader.read(&mut buf).map_err(|e| format!("read failed: {e}"))?;
                    if n == 0 {
                        break;
                    }
                    hasher.update(&buf[..n]);
                    writer
                        .write_all(&buf[..n])
                        .map_err(|e| format!("write failed: {e}"))?;
                    written += n as u64;
                }
                hasher.finalize().to_hex().to_string()
            }
            HashAlgorithm::Sha256 => {
                let mut hasher = sha2::Sha256::new();
                loop {
                    let n = reader.read(&mut buf).map_err(|e| format!("read failed: {e}"))?;
                    if n == 0 {
                        break;
                    }
                    hasher.update(&buf[..n]);
                    writer
                        .write_all(&buf[..n])
                        .map_err(|e| format!("write failed: {e}"))?;
                    written += n as u64;
                }
                hex::encode(hasher.finalize())
            }
        };

        writer
            .sync_all()
            .map_err(|e| format!("flush/sync temp file failed: {e}"))?;
        if let Some(mt) = src_mtime {
            let _ = writer.set_modified(mt);
        }
        drop(writer);

        if let Some(exp) = expected_hash_hex {
            if !streamed_hash.eq_ignore_ascii_case(exp) {
                return Err(format!(
                    "source content hash mismatch vs catalog (expected {}, got {})",
                    &exp[..exp.len().min(12)],
                    &streamed_hash[..streamed_hash.len().min(12)]
                ));
            }
        }

        // Re-read temp file from disk to verify written integrity before committing
        let verified = hash_file(&tmp_path, algo, false)
            .map_err(|e| format!("post-write verification hash failed: {e}"))?;
        if verified.bytes_read != written || !verified.hash_hex.eq_ignore_ascii_case(&streamed_hash)
        {
            return Err("post-write verification mismatch on destination disk".into());
        }

        Ok(verified.hash_hex)
    })();

    let verified_hash = match copy_outcome {
        Ok(h) => h,
        Err(err) => {
            let _ = fs::remove_file(&tmp_path);
            return VerifiedCopyResult {
                src_path: src_str,
                dst_path: dst_str,
                byte_size,
                status: CopyStatus::Failed,
                hash_hex: None,
                detail: Some(err),
            };
        }
    };

    // Final non-overwrite guard before rename
    if dst.exists() {
        let _ = fs::remove_file(&tmp_path);
        return VerifiedCopyResult {
            src_path: src_str,
            dst_path: dst_str,
            byte_size,
            status: CopyStatus::ConflictDifferentContent,
            hash_hex: None,
            detail: Some("destination appeared concurrently before commit (refusing overwrite)".into()),
        };
    }

    if let Err(err) = fs::rename(&tmp_path, dst) {
        let _ = fs::remove_file(&tmp_path);
        return VerifiedCopyResult {
            src_path: src_str,
            dst_path: dst_str,
            byte_size,
            status: CopyStatus::Failed,
            hash_hex: None,
            detail: Some(format!("commit rename failed: {err}")),
        };
    }

    VerifiedCopyResult {
        src_path: src_str,
        dst_path: dst_str,
        byte_size,
        status: CopyStatus::Copied,
        hash_hex: Some(verified_hash),
        detail: None,
    }
}

fn describe_conflict_diff(src: &Path, dst: &Path, reason: &str) -> String {
    format!(
        "{reason} | src={} vs dst={}",
        describe_file_brief(src),
        describe_file_brief(dst)
    )
}

fn describe_file_brief(path: &Path) -> String {
    let Ok(meta) = fs::metadata(path) else {
        return "unreadable".to_string();
    };
    let size_str = format_bytes_brief(meta.len());
    let mut attrs: Vec<String> = Vec::new();

    if let Some((w, h)) = probe_image_dimensions(path) {
        attrs.push(format!("{w}x{h}"));
    }
    if let Ok(mtime) = meta.modified() {
        let dt: chrono::DateTime<chrono::Local> = mtime.into();
        attrs.push(format!("mtime={}", dt.format("%Y-%m-%d %H:%M:%S")));
    }

    if attrs.is_empty() {
        size_str
    } else {
        format!("{size_str} ({})", attrs.join(", "))
    }
}

fn format_bytes_brief(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn probe_image_dimensions(path: &Path) -> Option<(u32, u32)> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_ascii_lowercase()))
        .unwrap_or_default();

    if let Some(m) = extract_native(path, &ext) {
        if let (Some(w), Some(h)) = (m.width, m.height) {
            if w > 0 && h > 0 {
                return Some((w as u32, h as u32));
            }
        }
    }
    if matches!(ext.as_str(), ".jpg" | ".jpeg") {
        return read_jpeg_dimensions(path);
    }
    None
}

/// Bounded JPEG SOF0/SOF1/SOF2 dimension probe (reads at most 64 KiB).
fn read_jpeg_dimensions(path: &Path) -> Option<(u32, u32)> {
    let mut f = File::open(path).ok()?;
    let mut buf = vec![0u8; 64 * 1024];
    let n = f.read(&mut buf).ok()?;
    let data = &buf[..n];
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }
    let mut i = 2usize;
    let mut steps = 0usize;
    while i + 4 < data.len() && steps < 256 {
        steps += 1;
        while i < data.len() && data[i] != 0xFF {
            i += 1;
        }
        while i < data.len() && data[i] == 0xFF {
            i += 1;
        }
        if i >= data.len() {
            break;
        }
        let marker = data[i];
        i += 1;
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        if matches!(marker, 0x01 | 0xD0..=0xD7) {
            continue;
        }
        if i + 2 > data.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([data[i], data[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > data.len() {
            break;
        }
        if matches!(marker, 0xC0..=0xC2) && seg_len >= 7 {
            let h = u16::from_be_bytes([data[i + 3], data[i + 4]]) as u32;
            let w = u16::from_be_bytes([data[i + 5], data[i + 6]]) as u32;
            if w > 0 && h > 0 {
                return Some((w, h));
            }
        }
        i += seg_len;
    }
    None
}

/// Strictly parse an interrupted copy temp filename generated by `verified_copy_file`
/// (`.wingpv-copy-<pid>-<seq>.tmp`). Returns `Some((pid, seq))` only on exact match.
pub fn parse_wingpv_copy_tmp_filename(file_name: &str) -> Option<(u32, u64)> {
    let inner = file_name
        .strip_prefix(".wingpv-copy-")?
        .strip_suffix(".tmp")?;
    let (pid_str, seq_str) = inner.split_once('-')?;
    if pid_str.is_empty()
        || seq_str.is_empty()
        || !pid_str.bytes().all(|b| b.is_ascii_digit())
        || !seq_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let pid = pid_str.parse::<u32>().ok()?;
    let seq = seq_str.parse::<u64>().ok()?;
    Some((pid, seq))
}

/// Discovered interrupted copy temp file (`.wingpv-copy-<pid>-<seq>.tmp`).
#[derive(Debug, Clone)]
pub struct StaleCopyTmpFile {
    pub path: PathBuf,
    pub pid: u32,
    pub seq: u64,
    pub byte_size: u64,
    pub age_secs: u64,
}

/// Non-destructively scan `root` (without following symlinks) for `.wingpv-copy-<pid>-<seq>.tmp` files.
pub fn find_wingpv_copy_tmp_files(root: &Path) -> Vec<StaleCopyTmpFile> {
    let now = std::time::SystemTime::now();
    let mut out = Vec::new();
    for entry in walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .flatten()
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str() else {
            continue;
        };
        let Some((pid, seq)) = parse_wingpv_copy_tmp_filename(name) else {
            continue;
        };
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let age_secs = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        out.push(StaleCopyTmpFile {
            path: entry.into_path(),
            pid,
            seq,
            byte_size: meta.len(),
            age_secs,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn dry_run_never_creates_dirs_or_files() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src.cr3");
        fs::write(&src, b"raw-photo-bytes").unwrap();
        let dst = tmp.path().join("nested").join("dir").join("src.cr3");

        let res = verified_copy_file(&src, &dst, HashAlgorithm::Blake3, None, true);
        assert_eq!(res.status, CopyStatus::WouldCopy);
        assert!(!dst.exists());
        assert!(!tmp.path().join("nested").exists());
    }

    #[test]
    fn verified_copy_succeeds_skips_identical_and_refuses_differing_overwrite() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("IMG_0001.CR3");
        fs::write(&src, b"canon-cr3-original").unwrap();
        let expected = hash_file(&src, HashAlgorithm::Blake3, false)
            .unwrap()
            .hash_hex;
        let dst = tmp.path().join("out").join("2026").join("IMG_0001.CR3");

        // 1. Fresh copy succeeds and verifies
        let r1 = verified_copy_file(&src, &dst, HashAlgorithm::Blake3, Some(&expected), false);
        assert_eq!(r1.status, CopyStatus::Copied);
        assert_eq!(fs::read(&dst).unwrap(), b"canon-cr3-original");

        // 2. Re-running with identical content skips safely
        let r2 = verified_copy_file(&src, &dst, HashAlgorithm::Blake3, Some(&expected), false);
        assert_eq!(r2.status, CopyStatus::SkippedIdentical);

        // 3. Differing content at destination is NEVER overwritten
        fs::write(&dst, b"different-existing-file").unwrap();
        let r3 = verified_copy_file(&src, &dst, HashAlgorithm::Blake3, Some(&expected), false);
        assert_eq!(r3.status, CopyStatus::ConflictDifferentContent);
        assert_eq!(fs::read(&dst).unwrap(), b"different-existing-file");
    }

    #[test]
    fn existing_destination_detects_same_size_edited_source_even_with_stale_expected_hash() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src").join("a.jpg");
        let dst = tmp.path().join("dst").join("a.jpg");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        fs::create_dir_all(dst.parent().unwrap()).unwrap();

        // Both start with the same 8-byte content; catalog records its hash.
        fs::write(&src, b"original").unwrap();
        fs::write(&dst, b"original").unwrap();
        let stale_catalog_hash = hash_file(&dst, HashAlgorithm::Blake3, false)
            .unwrap()
            .hash_hex;

        // Externally edit source to a different 8-byte content without rescanning.
        fs::write(&src, b"EDITED!!").unwrap();

        let res = verified_copy_file(
            &src,
            &dst,
            HashAlgorithm::Blake3,
            Some(&stale_catalog_hash),
            false,
        );
        assert_eq!(res.status, CopyStatus::ConflictDifferentContent);
        assert_eq!(fs::read(&src).unwrap(), b"EDITED!!");
        assert_eq!(fs::read(&dst).unwrap(), b"original");

        // When BOTH src and dst are edited to the same new content, but expected_hash_hex is
        // still the stale catalog hash, MUST NOT return SkippedIdentical (Fail Closed).
        fs::write(&dst, b"EDITED!!").unwrap();
        let res_both_stale = verified_copy_file(
            &src,
            &dst,
            HashAlgorithm::Blake3,
            Some(&stale_catalog_hash),
            false,
        );
        assert_eq!(res_both_stale.status, CopyStatus::Failed);

        // When src, dst, and expected_hash_hex all match, normal SkippedIdentical still works.
        let edited_hash = hash_file(&src, HashAlgorithm::Blake3, false)
            .unwrap()
            .hash_hex;
        let res_all_match = verified_copy_file(
            &src,
            &dst,
            HashAlgorithm::Blake3,
            Some(&edited_hash),
            false,
        );
        assert_eq!(res_all_match.status, CopyStatus::SkippedIdentical);
    }

    #[test]
    fn rejects_path_traversal_and_hash_mismatch() {
        let tmp = tempdir().unwrap();
        assert!(safe_join_rel_path(tmp.path(), "../escape.jpg", false).is_err());
        assert!(safe_join_rel_path(tmp.path(), "C:/evil/a.jpg", false).is_err());
        assert_eq!(
            safe_join_rel_path(tmp.path(), "2026/2026_11_22/IMG_1.CR3", false).unwrap(),
            tmp.path().join("2026").join("2026_11_22").join("IMG_1.CR3")
        );
        assert_eq!(
            safe_join_rel_path(tmp.path(), "2026/2026_11_22/IMG_1.CR3", true).unwrap(),
            tmp.path().join("IMG_1.CR3")
        );

        let src = tmp.path().join("corrupt.cr3");
        fs::write(&src, b"tampered-bytes").unwrap();
        let dst = tmp.path().join("out").join("corrupt.cr3");
        let r = verified_copy_file(
            &src,
            &dst,
            HashAlgorithm::Blake3,
            Some("0000000000000000000000000000000000000000000000000000000000000000"),
            false,
        );
        assert_eq!(r.status, CopyStatus::Failed);
        assert!(!dst.exists());
    }

    #[test]
    fn parses_only_exact_wingpv_copy_tmp_filenames() {
        assert_eq!(
            parse_wingpv_copy_tmp_filename(".wingpv-copy-12345-0.tmp"),
            Some((12345, 0))
        );
        assert_eq!(
            parse_wingpv_copy_tmp_filename(".wingpv-copy-999-42.tmp"),
            Some((999, 42))
        );
        assert_eq!(parse_wingpv_copy_tmp_filename("IMG_0001.CR3"), None);
        assert_eq!(parse_wingpv_copy_tmp_filename(".wingpv-copy-12345.tmp"), None);
        assert_eq!(parse_wingpv_copy_tmp_filename(".wingpv-copy-abc-1.tmp"), None);
        assert_eq!(parse_wingpv_copy_tmp_filename(".wingpv-copy-1-2-3.tmp"), None);
        assert_eq!(parse_wingpv_copy_tmp_filename("wingpv-copy-1-2.tmp"), None);
    }

    #[test]
    fn formats_and_parses_unique_work_copy_names() {
        assert_eq!(
            format_unique_work_copy_name(Some(12345), 99, "IMG_0001.CR3"),
            "WPV_12345_IMG_0001.CR3"
        );
        assert_eq!(
            format_unique_work_copy_name(Some(12345), 100, "IMG_0001.CR3.xmp"),
            "WPV_12345_IMG_0001.CR3.xmp"
        );
        // Idempotent: does not double-prefix
        assert_eq!(
            format_unique_work_copy_name(Some(12345), 99, "WPV_12345_IMG_0001.CR3"),
            "WPV_12345_IMG_0001.CR3"
        );
        assert_eq!(
            apply_unique_work_copy_rel_path("2026/2026_10_01/IMG_0001.CR3", Some(42), 7),
            "2026/2026_10_01/WPV_42_IMG_0001.CR3"
        );
        assert_eq!(parse_wpv_asset_id_from_name("WPV_12345_IMG_0001"), Some(12345));
        assert_eq!(
            parse_wpv_asset_id_from_name("wpv_12345_IMG_0001-Edit.jpg"),
            Some(12345)
        );
        assert_eq!(parse_wpv_asset_id_from_name("WPV_999.jpg"), Some(999));
        assert_eq!(parse_wpv_asset_id_from_name("WPV_0_IMG.jpg"), None);
        assert_eq!(parse_wpv_asset_id_from_name("IMG_0001.JPG"), None);
        // Custom prefix sanitization and formatting
        assert_eq!(sanitize_work_copy_prefix("AIRSHOW_").unwrap(), "AIRSHOW");
        assert!(sanitize_work_copy_prefix("../bad").is_err());
        assert_eq!(
            format_unique_work_copy_name_with_prefix(Some(42), 7, "IMG_0001.CR3", "AIRSHOW_"),
            "AIRSHOW_42_IMG_0001.CR3"
        );
    }
}
