use std::path::{Path, PathBuf};

use crate::error::{DbError, DbResult};

/// Validate that a catalog relative path is safe, normalized (`/`-separated), and cannot escape
/// its managed storage root via absolute paths, drive letters, backslashes, NUL bytes, or `..`.
pub(crate) fn validate_safe_rel_path(rel_path: &str) -> DbResult<()> {
    if rel_path.is_empty()
        || rel_path.len() > 4096
        || rel_path.starts_with('/')
        || rel_path.starts_with('\\')
        || rel_path.contains('\0')
        || rel_path.contains('\\')
        || rel_path.contains(':')
    {
        return Err(DbError::InvalidInput(format!(
            "unsafe rel_path '{rel_path}'"
        )));
    }
    for comp in rel_path.split('/') {
        if comp.is_empty() || comp == "." || comp == ".." {
            return Err(DbError::InvalidInput(format!(
                "unsafe path component in rel_path '{rel_path}'"
            )));
        }
    }
    Ok(())
}

/// Returns `true` if `meta` (obtained via `fs::symlink_metadata`) represents a symlink or
/// Windows reparse point (including NTFS junctions and volume mount points).
pub(crate) fn is_symlink_or_reparse(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

/// Validate `rel_path` and verify that every existing ancestor (and the target itself, if it
/// exists) under `root` is NOT a symlink or Windows reparse point (NTFS junction) and
/// canonicalizes strictly inside the canonicalized `root`.
///
/// - When `must_exist == true`, fails closed if the target path does not exist.
/// - When `must_exist == false`, stops checking once a non-existent component is reached (so it
///   can be called safely before `create_dir_all` or before `try_exists` in `verify`).
pub(crate) fn ensure_path_contained_in_root(
    root: &Path,
    rel_path: &str,
    must_exist: bool,
) -> DbResult<PathBuf> {
    validate_safe_rel_path(rel_path)?;
    let canon_root = std::fs::canonicalize(root).map_err(|e| {
        DbError::InvalidInput(format!(
            "refusing path '{rel_path}': cannot canonicalize approved storage root '{}': {e}",
            root.display()
        ))
    })?;

    let comps: Vec<&str> = rel_path.split('/').collect();
    let mut cur = root.to_path_buf();
    for (idx, comp) in comps.iter().enumerate() {
        let is_last = idx + 1 == comps.len();
        cur.push(comp);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if is_symlink_or_reparse(&meta) {
                    return Err(DbError::InvalidInput(format!(
                        "refusing path '{rel_path}': component '{}' is a symlink or reparse point",
                        cur.display()
                    )));
                }
                if !is_last && !meta.is_dir() {
                    return Err(DbError::InvalidInput(format!(
                        "refusing path '{rel_path}': ancestor '{}' is not a directory",
                        cur.display()
                    )));
                }
                let canon_cur = std::fs::canonicalize(&cur).map_err(|e| {
                    DbError::InvalidInput(format!(
                        "refusing path '{rel_path}': cannot canonicalize '{}': {e}",
                        cur.display()
                    ))
                })?;
                if !canon_cur.starts_with(&canon_root) {
                    return Err(DbError::InvalidInput(format!(
                        "refusing path '{rel_path}': '{}' resolves outside approved storage root '{}'",
                        cur.display(),
                        canon_root.display()
                    )));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if must_exist {
                    return Err(DbError::InvalidInput(format!(
                        "path not found inside approved storage root: '{}'",
                        cur.display()
                    )));
                }
                break;
            }
            Err(e) => {
                return Err(DbError::InvalidInput(format!(
                    "refusing path '{rel_path}': cannot inspect '{}': {e}",
                    cur.display()
                )));
            }
        }
    }

    Ok(root.join(rel_path))
}
