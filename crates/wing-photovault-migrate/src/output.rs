//! Output independence, same-entity alias protection, disk space check, and atomic exclusive publish.

use std::fs::{self, File};
use std::path::{Path, PathBuf};

use wing_photovault_core::platform::available_disk_bytes;

use crate::error::{MigrationError, MigrationErrorKind, MigrationResult, MigrationStage};
use crate::snapshot::{sidecar_path, SQLITE_SIDECARS};

/// Physical OS-level file identity (`(dev, ino)` on Unix; `(volume_serial_number, file_index)`
/// on Windows) used to verify staging file ownership before cleanup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(windows)]
    volume_serial_number: u64,
    #[cfg(windows)]
    file_index: u64,
    #[cfg(not(any(unix, windows)))]
    created: Option<std::time::SystemTime>,
}

impl FileIdentity {
    pub fn from_file(file: &File) -> Option<Self> {
        let meta = file.metadata().ok()?;
        if !meta.is_file() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self {
                dev: meta.dev(),
                ino: meta.ino(),
            })
        }
        #[cfg(windows)]
        {
            let info = winapi_util::file::information(file).ok()?;
            Some(Self {
                volume_serial_number: info.volume_serial_number(),
                file_index: info.file_index(),
            })
        }
        #[cfg(not(any(unix, windows)))]
        {
            meta.created().ok().map(|created| Self {
                created: Some(created),
            })
        }
    }

    pub fn from_regular_non_reparse_path(path: &Path) -> std::io::Result<Option<Self>> {
        let meta = fs::symlink_metadata(path)?;
        if is_symlink_or_reparse(&meta) || !meta.is_file() {
            return Ok(None);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Ok(Some(Self {
                dev: meta.dev(),
                ino: meta.ino(),
            }))
        }
        #[cfg(windows)]
        {
            let file = File::open(path)?;
            Ok(Self::from_file(&file))
        }
        #[cfg(not(any(unix, windows)))]
        {
            Ok(meta.created().ok().map(|created| Self {
                created: Some(created),
            }))
        }
    }
}

pub fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Canonicalize a non-existent target path's parent directory + file name so aliases via
/// `..`, symlinks, junctions, or case differences (Windows) are detected reliably.
fn resolve_candidate_normalized_path(path: &Path) -> Option<PathBuf> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path.file_name()?;
    let canon_parent = fs::canonicalize(parent).ok()?;
    Some(canon_parent.join(file_name))
}

fn paths_refer_to_same_slot(a: &Path, b: &Path) -> bool {
    if same_file::is_same_file(a, b).unwrap_or(false) {
        return true;
    }
    let Some(na) = resolve_candidate_normalized_path(a) else {
        return false;
    };
    let Some(nb) = resolve_candidate_normalized_path(b) else {
        return false;
    };
    #[cfg(windows)]
    {
        na.to_string_lossy().eq_ignore_ascii_case(&nb.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        na == nb
    }
}

/// Strictly validate that `out_path` is an unused, independent output path that:
/// - has an existing parent directory (does not silently traverse symlinks/reparse points on `out_path`)
/// - does NOT point to the same physical file or normalized path slot as `src_path` or its sidecars
/// - does NOT already exist (including an existing 0-byte empty file or symlink)
/// - has NO existing `-wal`, `-shm`, or `-journal` sidecars
pub fn validate_output_path_unused(
    src_path: &Path,
    out_path: &Path,
    stage: MigrationStage,
) -> MigrationResult<PathBuf> {
    if out_path.as_os_str().is_empty() {
        return Err(MigrationError::new(
            stage,
            MigrationErrorKind::InvalidPath("output path is empty".to_string()),
        ));
    }
    let Some(file_name) = out_path.file_name() else {
        return Err(MigrationError::new(
            stage,
            MigrationErrorKind::InvalidPath(format!(
                "output path '{}' has no file name",
                out_path.display()
            )),
        ));
    };
    if file_name.is_empty() {
        return Err(MigrationError::new(
            stage,
            MigrationErrorKind::InvalidPath(format!(
                "output path '{}' has an empty file name",
                out_path.display()
            )),
        ));
    }

    let parent = out_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    match fs::metadata(parent) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(MigrationError::new(
                stage,
                MigrationErrorKind::InvalidPath(format!(
                    "output parent '{}' is not a directory",
                    parent.display()
                )),
            ));
        }
        Err(e) => {
            return Err(MigrationError::new(
                stage,
                MigrationErrorKind::InvalidPath(format!(
                    "output parent directory '{}' is not accessible: {e}",
                    parent.display()
                )),
            ));
        }
    }

    // 1. Refuse if output points to the same physical file or slot as input (or input's sidecars).
    if paths_refer_to_same_slot(src_path, out_path) {
        return Err(MigrationError::new(
            stage,
            MigrationErrorKind::OutputConflict(format!(
                "output path '{}' refers to the same entity as input '{}'; output must be a distinct new file",
                out_path.display(),
                src_path.display()
            )),
        ));
    }
    for ext in SQLITE_SIDECARS {
        let src_side = sidecar_path(src_path, ext);
        if paths_refer_to_same_slot(&src_side, out_path) {
            return Err(MigrationError::new(
                stage,
                MigrationErrorKind::OutputConflict(format!(
                    "output path '{}' collides with source sidecar '{}'",
                    out_path.display(),
                    src_side.display()
                )),
            ));
        }
    }

    // 2. Refuse if output already exists (including 0-byte empty file, directory, symlink, or reparse point).
    match fs::symlink_metadata(out_path) {
        Ok(meta) => {
            let kind = if is_symlink_or_reparse(&meta) {
                "symlink/reparse point"
            } else if meta.is_dir() {
                "directory"
            } else if meta.len() == 0 {
                "existing 0-byte empty file"
            } else {
                "existing file"
            };
            return Err(MigrationError::new(
                stage,
                MigrationErrorKind::OutputConflict(format!(
                    "output path '{}' already exists ({kind}); refusing to overwrite or adopt existing path",
                    out_path.display()
                )),
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(MigrationError::new(stage, MigrationErrorKind::Io(e))),
    }

    // 3. Refuse if any SQLite sidecar (-wal/-shm/-journal) already exists for output path.
    for ext in SQLITE_SIDECARS {
        let side = sidecar_path(out_path, ext);
        if fs::symlink_metadata(&side).is_ok() {
            return Err(MigrationError::new(
                stage,
                MigrationErrorKind::OutputConflict(format!(
                    "output path '{}' already has SQLite sidecar '{}'; choose a clean unused output path",
                    out_path.display(),
                    side.display()
                )),
            ));
        }
    }

    Ok(parent.to_path_buf())
}

/// Check available disk space on `out_parent` before copying or writing anything.
///
/// Requires at least `source_total_bytes * 2 + safety_margin + min_free_bytes`.
pub fn check_free_space(
    out_parent: &Path,
    source_total_bytes: u64,
    min_free_bytes: u64,
    available_override: Option<u64>,
    stage: MigrationStage,
) -> MigrationResult<u64> {
    // 2x source size (private snapshot + v11 output) + 1 MiB minimum working overhead + user reserve
    const WORKING_OVERHEAD_BYTES: u64 = 1024 * 1024;
    let required_bytes = source_total_bytes
        .saturating_mul(2)
        .saturating_add(WORKING_OVERHEAD_BYTES)
        .saturating_add(min_free_bytes);

    let available = match available_override {
        Some(v) => v,
        None => available_disk_bytes(out_parent).ok_or_else(|| {
            MigrationError::new(
                stage,
                MigrationErrorKind::InvalidPath(format!(
                    "failed to query available disk space for output directory '{}'",
                    out_parent.display()
                )),
            )
        })?,
    };

    if available < required_bytes {
        return Err(MigrationError::new(
            stage,
            MigrationErrorKind::InsufficientSpace {
                required_bytes,
                available_bytes: available,
            },
        ));
    }

    Ok(available)
}

/// Publish `staging_db` exclusively to `out_path` via `fs::hard_link`.
///
/// - Never overwrites an existing file (fails atomically with `OutputConflict` if a competitor
///   appeared after preflight).
/// - Never deletes `out_path` on error.
/// - Verifies `staging_db`'s physical `FileIdentity` before publishing.
pub fn publish_exclusive(
    staging_db: &Path,
    expected_staging_id: Option<&FileIdentity>,
    out_path: &Path,
    stage: MigrationStage,
) -> MigrationResult<()> {
    // Verify staging file identity before publishing.
    if let Some(expected) = expected_staging_id {
        let actual = FileIdentity::from_regular_non_reparse_path(staging_db)
            .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Io(e)))?;
        if actual.as_ref() != Some(expected) {
            return Err(MigrationError::new(
                stage,
                MigrationErrorKind::InconsistentSnapshot(format!(
                    "staging file '{}' identity changed before publish; aborting",
                    staging_db.display()
                )),
            ));
        }
    }

    // Re-check output sidecars right before hard_link.
    for ext in SQLITE_SIDECARS {
        let side = sidecar_path(out_path, ext);
        if fs::symlink_metadata(&side).is_ok() {
            return Err(MigrationError::new(
                stage,
                MigrationErrorKind::OutputConflict(format!(
                    "competitor sidecar '{}' appeared before publish; preserving competitor and aborting",
                    side.display()
                )),
            ));
        }
    }

    match fs::hard_link(staging_db, out_path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(MigrationError::new(
            stage,
            MigrationErrorKind::OutputConflict(format!(
                "competitor file appeared at '{}' before publish; preserving existing file and aborting",
                out_path.display()
            )),
        )),
        Err(e) => Err(MigrationError::new(stage, MigrationErrorKind::Io(e))),
    }
}
