use std::fs;
use std::path::{Path, PathBuf};

use wing_photovault_core::hashing::hash_file;

use crate::database::Database;
use crate::model::{JournalOpType, JournalRow};
use crate::repo::storage::{
    ensure_path_contained_in_root, is_symlink_or_reparse, validate_safe_rel_path,
    IdentityRequirement, StoragePolicy,
};

use super::{parse_hash_algo, EntityObservation};
#[allow(clippy::too_many_arguments)]
fn observe_storage_file(
    db: &Database,
    host_id: &str,
    identity_req: IdentityRequirement,
    storage_id: &str,
    rel_path: &str,
    expected_algo: Option<&str>,
    expected_hash: Option<&str>,
    expected_size: Option<i64>,
    dry_run: bool,
) -> (EntityObservation, Option<PathBuf>) {
    if let Err(e) = validate_safe_rel_path(rel_path) {
        return (
            EntityObservation::Unavailable {
                reason: format!("unsafe relative path '{rel_path}': {e}"),
            },
            None,
        );
    }

    let assessment = match db.verify_live_for_operation(
        storage_id,
        host_id,
        StoragePolicy::ReadSource,
        identity_req,
        false,
        dry_run,
    ) {
        Ok(a) => a,
        Err(e) => {
            return (
                EntityObservation::Unavailable {
                    reason: format!("storage '{storage_id}' unavailable or failed live probe: {e}"),
                },
                None,
            );
        }
    };

    let Some(root) = assessment.root_path else {
        return (
            EntityObservation::Unavailable {
                reason: format!("storage '{storage_id}' has no mounted root path on host '{host_id}'"),
            },
            None,
        );
    };

    // Verify parent directory containment BEFORE checking `symlink_metadata`, so a missing
    // leaf under a symlink/junction pointing outside `root` is reported as `Unavailable` (Held),
    // never `Missing`.
    if let Err(e) = ensure_path_contained_in_root(&root, rel_path, false) {
        return (
            EntityObservation::Unavailable {
                reason: format!(
                    "parent path of '{rel_path}' escaped mount root '{}' (possible symlink/junction): {e}",
                    root.display()
                ),
            },
            Some(root),
        );
    }

    let candidate = root.join(rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
    let meta = match fs::symlink_metadata(&candidate) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (EntityObservation::Missing, Some(root));
        }
        Err(e) => {
            return (
                EntityObservation::Unavailable {
                    reason: format!("failed to inspect '{}': {e}", candidate.display()),
                },
                Some(root),
            );
        }
    };

    if is_symlink_or_reparse(&meta) || !meta.is_file() {
        return (
            EntityObservation::Unavailable {
                reason: format!("path '{}' is a symlink/reparse point or not a regular file", candidate.display()),
            },
            Some(root),
        );
    }

    if let Err(e) = ensure_path_contained_in_root(&root, rel_path, true) {
        return (
            EntityObservation::Unavailable {
                reason: format!("path '{}' escaped mount root '{}': {e}", candidate.display(), root.display()),
            },
            Some(root),
        );
    }

    let Some(algo) = parse_hash_algo(expected_algo) else {
        return (
            EntityObservation::Unverifiable {
                reason: format!("missing or unsupported hash algorithm ({expected_algo:?})"),
            },
            Some(root),
        );
    };
    let Some(exp_hash) = expected_hash.filter(|s| !s.is_empty()) else {
        return (
            EntityObservation::Unverifiable {
                reason: "missing expected_hash in journal entry".to_string(),
            },
            Some(root),
        );
    };

    let hashed = match hash_file(&candidate, algo, false) {
        Ok(h) => h,
        Err(e) => {
            return (
                EntityObservation::Unavailable {
                    reason: format!("failed to hash '{}': {e}", candidate.display()),
                },
                Some(root),
            );
        }
    };

    if let Some(exp_sz) = expected_size {
        if exp_sz >= 0 && hashed.bytes_read != exp_sz as u64 {
            return (
                EntityObservation::DifferentContent {
                    byte_size: hashed.bytes_read,
                    actual_hash: hashed.hash_hex,
                },
                Some(root),
            );
        }
    }

    if hashed.hash_hex == exp_hash {
        (
            EntityObservation::Matched {
                byte_size: hashed.bytes_read,
                actual_hash: hashed.hash_hex,
            },
            Some(root),
        )
    } else {
        (
            EntityObservation::DifferentContent {
                byte_size: hashed.bytes_read,
                actual_hash: hashed.hash_hex,
            },
            Some(root),
        )
    }
}

/// Observe an external (non-managed) source path for `ingest` operations (`src_storage_id IS NULL`).
///
/// Never opens paths belonging to a different host (returns `Unverifiable` -> `Held`).
fn observe_external_ingest_source(
    current_host_id: &str,
    entry_host_id: Option<&str>,
    ext_path_str: &str,
    expected_algo: Option<&str>,
    expected_hash: Option<&str>,
    expected_size: Option<i64>,
) -> EntityObservation {
    if entry_host_id != Some(current_host_id) {
        return EntityObservation::Unverifiable {
            reason: format!(
                "external ingest source belongs to host {entry_host_id:?}, not current host '{current_host_id}'; refusing to open cross-host path"
            ),
        };
    }
    let path = Path::new(ext_path_str);
    if !path.is_absolute() {
        return EntityObservation::Unverifiable {
            reason: format!(
                "external ingest source '{ext_path_str}' is not an absolute path; refusing to resolve against current working directory"
            ),
        };
    }
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return EntityObservation::Missing,
        Err(e) => {
            return EntityObservation::Unavailable {
                reason: format!("failed to inspect external source '{}': {e}", path.display()),
            };
        }
    };
    if is_symlink_or_reparse(&meta) || !meta.is_file() {
        return EntityObservation::Unavailable {
            reason: format!(
                "external source '{}' is a symlink/reparse point or not a regular file",
                path.display()
            ),
        };
    }
    let Some(algo) = parse_hash_algo(expected_algo) else {
        return EntityObservation::Unverifiable {
            reason: format!("missing or unsupported hash algorithm ({expected_algo:?})"),
        };
    };
    let Some(exp_hash) = expected_hash.filter(|s| !s.is_empty()) else {
        return EntityObservation::Unverifiable {
            reason: "missing expected_hash in journal entry".to_string(),
        };
    };
    let hashed = match hash_file(path, algo, false) {
        Ok(h) => h,
        Err(e) => {
            return EntityObservation::Unavailable {
                reason: format!("failed to hash external source '{}': {e}", path.display()),
            };
        }
    };
    if let Some(exp_sz) = expected_size {
        if exp_sz >= 0 && hashed.bytes_read != exp_sz as u64 {
            return EntityObservation::DifferentContent {
                byte_size: hashed.bytes_read,
                actual_hash: hashed.hash_hex,
            };
        }
    }
    if hashed.hash_hex == exp_hash {
        EntityObservation::Matched {
            byte_size: hashed.bytes_read,
            actual_hash: hashed.hash_hex,
        }
    } else {
        EntityObservation::DifferentContent {
            byte_size: hashed.bytes_read,
            actual_hash: hashed.hash_hex,
        }
    }
}

pub(super) fn observe_entry_endpoints(
    db: &Database,
    host_id: &str,
    identity_req: IdentityRequirement,
    row: &JournalRow,
    dry_run: bool,
) -> (
    Option<EntityObservation>,
    Option<PathBuf>,
    Option<EntityObservation>,
    Option<PathBuf>,
) {
    let is_ingest = JournalOpType::parse_str(&row.op_type) == Some(JournalOpType::Ingest);
    let (src_obs, src_root) = match (row.src_storage_id.as_deref(), row.src_rel_path.as_deref()) {
        (Some(st), Some(rel)) => {
            let (obs, root) = observe_storage_file(
                db,
                host_id,
                identity_req,
                st,
                rel,
                row.expected_algo.as_deref(),
                row.expected_hash.as_deref(),
                row.byte_size,
                dry_run,
            );
            (Some(obs), root)
        }
        (None, Some(ext_rel)) if is_ingest => (
            Some(observe_external_ingest_source(
                host_id,
                row.host_id.as_deref(),
                ext_rel,
                row.expected_algo.as_deref(),
                row.expected_hash.as_deref(),
                row.byte_size,
            )),
            None,
        ),
        _ => (None, None),
    };
    let (dst_obs, dst_root) = match (row.dst_storage_id.as_deref(), row.dst_rel_path.as_deref()) {
        (Some(st), Some(rel)) => {
            let (obs, root) = observe_storage_file(
                db,
                host_id,
                identity_req,
                st,
                rel,
                row.expected_algo.as_deref(),
                row.expected_hash.as_deref(),
                row.byte_size,
                dry_run,
            );
            (Some(obs), root)
        }
        _ => (None, None),
    };
    (src_obs, src_root, dst_obs, dst_root)
}

/// Parse a staging filename `.wingpv-tmp-{journal_id}-{uuid}` and return `journal_id`.
pub(super) fn parse_tmp_filename(file_name: &str) -> Option<i64> {
    let rest = file_name.strip_prefix(".wingpv-tmp-")?;
    let dash = rest.find('-')?;
    let id_str = &rest[..dash];
    let suffix = &rest[dash + 1..];
    if id_str.is_empty() || suffix.is_empty() {
        return None;
    }
    id_str.parse::<i64>().ok()
}

/// Recursively discover `.wingpv-tmp-{journal_id}-{uuid}` files under `root` without
/// following symlinks or Windows reparse points.
pub(super) fn find_tmp_files(root: &Path) -> Vec<(Option<i64>, PathBuf)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if is_symlink_or_reparse(&meta) {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                    if let Some(jid) = parse_tmp_filename(name) {
                        out.push((Some(jid), path));
                    }
                }
            }
        }
    }
    out
}

pub(super) fn check_same_physical_file_for_backup(
    row: &JournalRow,
    src_root: Option<&Path>,
    dst_root: Option<&Path>,
) -> Option<String> {
    let (Some(sr), Some(srel), Some(dr), Some(drel)) = (
        src_root,
        row.src_rel_path.as_deref(),
        dst_root,
        row.dst_rel_path.as_deref(),
    ) else {
        return None;
    };
    let sp = sr.join(srel.replace('/', std::path::MAIN_SEPARATOR_STR));
    let dp = dr.join(drel.replace('/', std::path::MAIN_SEPARATOR_STR));
    if !sp.exists() || !dp.exists() {
        return None;
    }
    match same_file::is_same_file(&sp, &dp) {
        Ok(true) => Some(format!(
            "self-backup detected: source '{}' and destination '{}' refer to the same physical file; holding",
            sp.display(),
            dp.display()
        )),
        Ok(false) => None,
        Err(e) => Some(format!(
            "failed to verify physical independence of source and destination: {e}; holding"
        )),
    }
}
