use std::collections::HashSet;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use walkdir::WalkDir;

use crate::config::StorageConfig;
use crate::model::{classify_extension, MediaKind};
use crate::platform::{META_BACKUP_DIR_NAME, QUARANTINE_DIR_NAME, TRASH_DIR_NAME};

#[derive(Debug, Clone)]
pub struct DiscoveredFile {
    pub abs_path: PathBuf,
    pub rel_path: String,
    pub file_name: String,
    pub file_stem: String,
    pub ext: String,
    pub byte_size: u64,
    pub mtime_ns: i64,
    pub ctime_ns: Option<i64>,
    pub media_kind: MediaKind,
    pub format: String,
}

#[derive(Debug, Default)]
pub struct DiscoveryReport {
    pub files: Vec<DiscoveredFile>,
    pub errors: Vec<String>,
}

/// Stream matching files from a storage root one by one without buffering the whole catalog
/// in memory (32-bit and million-file safe).
///
/// Returning `ControlFlow::Break(())` stops directory traversal immediately.
pub fn walk_storage_files<F>(
    storage: &StorageConfig,
    allowed_exts: &HashSet<String>,
    follow_symlinks: bool,
    mut on_event: F,
) where
    F: FnMut(Result<DiscoveredFile, String>) -> ControlFlow<()>,
{
    let normalized_excludes: Vec<String> = storage
        .exclude_paths
        .iter()
        .map(|p| normalize_for_prefix_match(p))
        .collect();

    let walker = WalkDir::new(&storage.root)
        .follow_links(follow_symlinks)
        .into_iter()
        .filter_entry(|entry| {
            // Always skip reserved WING hidden directories (`.wing-photovault-meta`,
            // `.wing-photovault-trash`, `.wing-photovault-quarantine`).
            if entry.depth() > 0 && entry.file_type().is_dir() {
                if let Some(name) = entry.file_name().to_str() {
                    if name.eq_ignore_ascii_case(META_BACKUP_DIR_NAME)
                        || name.eq_ignore_ascii_case(TRASH_DIR_NAME)
                        || name.eq_ignore_ascii_case(QUARANTINE_DIR_NAME)
                    {
                        return false;
                    }
                }
            }
            if normalized_excludes.is_empty() {
                return true;
            }
            let norm = normalize_for_prefix_match(entry.path());
            !normalized_excludes
                .iter()
                .any(|ex| norm == *ex || norm.starts_with(&format!("{ex}/")))
        });

    for entry_res in walker {
        let entry = match entry_res {
            Ok(e) => e,
            Err(err) => {
                if on_event(Err(err.to_string())).is_break() {
                    break;
                }
                continue;
            }
        };

        if !entry.file_type().is_file() {
            continue;
        }

        let abs_path = entry.path().to_path_buf();
        let file_name = abs_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();

        // Skip macOS AppleDouble resource-fork metadata files (e.g. `._IMG_0001.JPG`)
        if file_name.starts_with("._") {
            continue;
        }

        let ext = match abs_path.extension().and_then(|e| e.to_str()) {
            Some(e) => format!(".{}", e.to_ascii_lowercase()),
            None => continue,
        };

        if !allowed_exts.contains(&ext) {
            continue;
        }

        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(err) => {
                if on_event(Err(format!("{}: {err}", abs_path.display()))).is_break() {
                    break;
                }
                continue;
            }
        };

        let rel_path = match abs_path.strip_prefix(&storage.root) {
            Ok(rel) => to_forward_slash_path(rel),
            Err(err) => {
                if on_event(Err(format!("{}: {err}", abs_path.display()))).is_break() {
                    break;
                }
                continue;
            }
        };

        let file_stem = abs_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();

        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
            .unwrap_or(0);
        let ctime_ns = extract_ctime_ns(&meta);

        let (media_kind, format) = classify_extension(&ext);

        let discovered = DiscoveredFile {
            abs_path,
            rel_path,
            file_name,
            file_stem,
            ext,
            byte_size: meta.len(),
            mtime_ns,
            ctime_ns,
            media_kind,
            format: format.to_string(),
        };

        if on_event(Ok(discovered)).is_break() {
            break;
        }
    }
}

/// Non-destructively walk a storage root, skipping excluded paths and non-matching extensions.
pub fn discover_storage_files(
    storage: &StorageConfig,
    allowed_exts: &HashSet<String>,
    follow_symlinks: bool,
) -> DiscoveryReport {
    let mut report = DiscoveryReport::default();
    walk_storage_files(storage, allowed_exts, follow_symlinks, |ev| {
        match ev {
            Ok(f) => report.files.push(f),
            Err(e) => report.errors.push(e),
        }
        ControlFlow::Continue(())
    });
    report
}

fn extract_ctime_ns(meta: &std::fs::Metadata) -> Option<i64> {
    #[cfg(unix)]
    {
        // Use POSIX `st_ctime` (inode status change time) rather than `meta.created()`
        // (birth time / `statx`), which is unsupported on older kernels such as Linux 3.10
        // and does not reflect `rsync -a` writes onto a backup volume.
        use std::os::unix::fs::MetadataExt;
        let secs = meta.ctime();
        let nsecs = meta.ctime_nsec();
        if secs >= 0 {
            Some(
                secs.saturating_mul(1_000_000_000)
                    .saturating_add(nsecs.clamp(0, 999_999_999)),
            )
        } else {
            None
        }
    }
    #[cfg(not(unix))]
    {
        meta.created()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
    }
}

fn to_forward_slash_path(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

fn normalize_for_prefix_match(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    let trimmed = s.trim_end_matches('/');
    if cfg!(windows) {
        trimmed.to_ascii_lowercase()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AccessMode, BackupMode, MediaType, StorageTier};
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn discovers_matching_files_and_skips_excluded_paths() {
        let dir = tempdir().unwrap();
        let keep_dir = dir.path().join("2026").join("2026_11_24").join("100EOSR5");
        let skip_dir = dir.path().join("_Showcase");
        let meta_dir = dir.path().join(META_BACKUP_DIR_NAME);
        let trash_dir = dir.path().join(TRASH_DIR_NAME);
        let quarantine_dir = dir.path().join(QUARANTINE_DIR_NAME);
        fs::create_dir_all(&keep_dir).unwrap();
        fs::create_dir_all(&skip_dir).unwrap();
        fs::create_dir_all(&meta_dir).unwrap();
        fs::create_dir_all(&trash_dir).unwrap();
        fs::create_dir_all(&quarantine_dir).unwrap();

        fs::write(keep_dir.join("IMG_0001.CR3"), b"raw").unwrap();
        fs::write(keep_dir.join("IMG_0001.JPG"), b"jpg").unwrap();
        fs::write(keep_dir.join("._IMG_0001.JPG"), b"appledouble").unwrap();
        fs::write(keep_dir.join(".__MG_1371.JPG"), b"appledouble").unwrap();
        fs::write(keep_dir.join("notes.txt"), b"ignore").unwrap();
        fs::write(skip_dir.join("best.jpg"), b"excluded").unwrap();
        fs::write(meta_dir.join("should_ignore.jpg"), b"meta").unwrap();
        fs::write(trash_dir.join("trashed_ignore.jpg"), b"trash").unwrap();
        fs::write(quarantine_dir.join("quar_ignore.jpg"), b"quar").unwrap();

        let storage = StorageConfig {
            id: "test_ssd".into(),
            root: dir.path().to_path_buf(),
            media: MediaType::Nvme,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("pc-nvme-test".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![skip_dir],
        };
        let exts: HashSet<String> = [".jpg", ".cr3"].into_iter().map(String::from).collect();

        let report = discover_storage_files(&storage, &exts, false);
        assert!(report.errors.is_empty());
        assert_eq!(report.files.len(), 2);
        assert!(report
            .files
            .iter()
            .any(|f| f.rel_path == "2026/2026_11_24/100EOSR5/IMG_0001.CR3"));

        // Verify streaming early-stop via ControlFlow::Break
        let mut streamed = 0usize;
        walk_storage_files(&storage, &exts, false, |ev| {
            if ev.is_ok() {
                streamed += 1;
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        });
        assert_eq!(streamed, 1);
    }
}
