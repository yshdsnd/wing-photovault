use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::copy::safe_join_rel_path;
use wing_photovault_db::{Database, RestoreCommitMode, VaultRestoreDest};

use crate::common::fmt_vault_path;
use crate::storage_guard::{
    assert_not_inside_protected_storage, canonicalize_nearest_existing, guard_storage,
    is_protected_storage, StoragePolicy,
};

/// Parsed `--to <DEST>` target for `quarantine --restore` and `trash --restore`.
#[derive(Debug, Clone)]
pub(crate) enum ParsedRestoreTo {
    /// Inside a configured Vault storage (`storage_id:rel_path`, or a local path inside a storage root).
    Vault {
        storage_id: String,
        rel_path: String,
        explicit_dir: bool,
    },
    /// Outside any configured Vault storage (export / rescue to an arbitrary local path).
    External {
        path: PathBuf,
        explicit_dir: bool,
    },
}

/// Resolved concrete destination for restoring a single quarantine/trash record.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedRestoreDest {
    pub(crate) abs_path: PathBuf,
    pub(crate) vault_target: Option<(String, String)>,
    pub(crate) is_alternate_dest: bool,
    pub(crate) conflict_renamed: bool,
}

impl ResolvedRestoreDest {
    pub(crate) fn display_label(&self) -> String {
        match &self.vault_target {
            Some((st, rel)) => fmt_vault_path(st, rel),
            None => self.abs_path.display().to_string(),
        }
    }

    pub(crate) fn detail_note(&self) -> Option<String> {
        if !self.is_alternate_dest {
            return None;
        }
        let mut note = format!("-> {}", self.display_label());
        if self.vault_target.is_none() {
            note.push_str(" (external)");
        }
        if self.conflict_renamed {
            note.push_str(" (renamed on conflict)");
        }
        Some(note)
    }

    pub(crate) fn journal_dst_fields(&self) -> (Option<String>, Option<String>) {
        match &self.vault_target {
            Some((st_id, rel)) => (Some(st_id.clone()), Some(rel.clone())),
            None => (None, Some(self.abs_path.to_string_lossy().into_owned())),
        }
    }

    pub(crate) fn commit_mode(&self, byte_size: i64) -> RestoreCommitMode {
        if !self.is_alternate_dest {
            RestoreCommitMode::Original
        } else if let Some((dst_st, dst_rel)) = &self.vault_target {
            RestoreCommitMode::VaultPath(build_vault_restore_dest(
                dst_st,
                dst_rel,
                &self.abs_path,
                byte_size,
            ))
        } else {
            RestoreCommitMode::External
        }
    }
}

/// Parse `--to <DEST>` into either a Vault-managed target or an External local path.
/// Automatically detects when a local filesystem path falls inside any configured storage root
/// so Fail-Closed protection and DB catalog consistency are always upheld.
pub(crate) fn parse_restore_to_spec(raw: &str, cfg: &Config) -> Result<ParsedRestoreTo> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("`--to` destination cannot be empty");
    }
    let explicit_dir = trimmed.ends_with('/') || trimmed.ends_with('\\');

    // Check explicit `storage_id:rel_path` syntax (excluding Windows drive letters like `C:\...` or `C:/...`).
    if let Some((head, tail)) = trimmed.split_once(':') {
        let is_drive_letter =
            head.len() == 1 && head.bytes().all(|b| b.is_ascii_alphabetic());
        if !is_drive_letter && !head.contains('/') && !head.contains('\\') {
            if head.is_empty() {
                anyhow::bail!("invalid `--to` destination '{trimmed}': missing storage ID before ':'");
            }
            if cfg.storages.iter().any(|s| s.id == head) {
                let norm = tail
                    .replace('\\', "/")
                    .trim_matches('/')
                    .to_string();
                return Ok(ParsedRestoreTo::Vault {
                    storage_id: head.to_string(),
                    rel_path: norm,
                    explicit_dir,
                });
            }
            let known: Vec<&str> = cfg.storages.iter().map(|s| s.id.as_str()).collect();
            anyhow::bail!(
                "unknown storage ID '{head}' in `--to {trimmed}` (configured: {})",
                known.join(", ")
            );
        }
    }

    let local_path = PathBuf::from(trimmed);
    let probe_canon = canonicalize_nearest_existing(&local_path);
    // Evaluate ALL matching storages (never first-match):
    // 1. If ANY matching storage is protected (`read_only`, `external`, `backup`), select it so it is refused Fail Closed.
    // 2. Otherwise pick the most-specific (deepest) writable storage root.
    let mut best_protected: Option<(&StorageConfig, usize, String)> = None;
    let mut best_writable: Option<(&StorageConfig, usize, String)> = None;
    for st in &cfg.storages {
        let root_canon = canonicalize_nearest_existing(&st.root);
        if let Ok(rel) = probe_canon.strip_prefix(&root_canon) {
            let depth = root_canon.as_os_str().len();
            let norm = rel
                .to_string_lossy()
                .replace('\\', "/")
                .trim_matches('/')
                .to_string();
            let is_protected = is_protected_storage(st);
            if is_protected {
                if best_protected
                    .as_ref()
                    .map(|(_, d, _)| depth > *d)
                    .unwrap_or(true)
                {
                    best_protected = Some((st, depth, norm));
                }
            } else if st.root.exists()
                && best_writable
                    .as_ref()
                    .map(|(_, d, _)| depth > *d)
                    .unwrap_or(true)
            {
                best_writable = Some((st, depth, norm));
            }
        }
    }
    if let Some((st, _, norm)) = best_protected.or(best_writable) {
        return Ok(ParsedRestoreTo::Vault {
            storage_id: st.id.clone(),
            rel_path: norm,
            explicit_dir,
        });
    }

    Ok(ParsedRestoreTo::External {
        path: local_path,
        explicit_dir,
    })
}

/// Fail-Closed preflight for an external destination directory or parent path:
/// refuses symlinks and non-directory ancestors.
fn preflight_external_ancestor(path: &Path, expect_dir: bool) -> Result<()> {
    let start = if expect_dir {
        Some(path)
    } else {
        // If the exact file target exists and is a symlink or directory, reject it immediately.
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            if meta.file_type().is_symlink() {
                anyhow::bail!(
                    "refusing to restore onto symlink '{}' (Fail Closed)",
                    path.display()
                );
            }
            if meta.is_dir() {
                anyhow::bail!(
                    "destination '{}' is an existing directory, not a file path",
                    path.display()
                );
            }
        }
        path.parent().filter(|p| !p.as_os_str().is_empty())
    };

    let mut probe = start;
    while let Some(p) = probe {
        match std::fs::symlink_metadata(p) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    anyhow::bail!(
                        "invalid `--to` destination '{}': '{}' is a symlink or non-directory (Fail Closed)",
                        path.display(),
                        p.display()
                    );
                }
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                probe = p.parent().filter(|parent| !parent.as_os_str().is_empty());
            }
            Err(err) => {
                anyhow::bail!(
                    "failed to inspect `--to` destination '{}' (at '{}'): {err}",
                    path.display(),
                    p.display()
                );
            }
        }
    }
    Ok(())
}

/// Generate a non-colliding sibling filename (`<stem>_restored.<ext>`, `<stem>_restored_2.<ext>`, ...)
/// when `--rename-on-conflict` is enabled.
fn pick_non_conflicting_path(
    base_abs: &Path,
    base_rel: Option<&str>,
    reserved: &HashSet<PathBuf>,
) -> Result<(PathBuf, Option<String>)> {
    let parent_abs = base_abs
        .parent()
        .ok_or_else(|| anyhow::anyhow!("cannot rename root path '{}'", base_abs.display()))?;
    let file_name = base_abs
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| anyhow::anyhow!("invalid UTF-8 file name in '{}'", base_abs.display()))?;
    let (stem, ext) = match file_name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && !e.is_empty() => (s, Some(e)),
        _ => (file_name, None),
    };
    let rel_parent = base_rel.and_then(|r| r.rsplit_once('/').map(|(p, _)| p));

    for idx in 1..=10_000u32 {
        let candidate_name = match (idx, ext) {
            (1, Some(e)) => format!("{stem}_restored.{e}"),
            (1, None) => format!("{stem}_restored"),
            (n, Some(e)) => format!("{stem}_restored_{n}.{e}"),
            (n, None) => format!("{stem}_restored_{n}"),
        };
        let cand_abs = parent_abs.join(&candidate_name);
        if !cand_abs.exists() && !reserved.contains(&cand_abs) {
            let cand_rel = base_rel.map(|_| match rel_parent {
                Some(p) if !p.is_empty() => format!("{p}/{candidate_name}"),
                _ => candidate_name.clone(),
            });
            return Ok((cand_abs, cand_rel));
        }
    }
    anyhow::bail!(
        "exhausted 10,000 conflict-rename attempts for '{}'",
        base_abs.display()
    );
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_single_restore_dest(
    db: &Database,
    storage_map: &HashMap<&str, &StorageConfig>,
    orig_storage_id: &str,
    orig_rel_path: &str,
    to_spec: Option<&ParsedRestoreTo>,
    multi_target: bool,
    multi_storage: bool,
    rename_on_conflict: bool,
    reserved_paths: &mut HashSet<PathBuf>,
) -> Result<ResolvedRestoreDest> {
    let orig_basename = orig_rel_path
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(orig_rel_path);

    let (mut abs_path, mut vault_target, mut is_alternate_dest) = match to_spec {
        None => {
            let Some(&st) = storage_map.get(orig_storage_id) else {
                anyhow::bail!("original storage '{orig_storage_id}' not configured");
            };
            guard_storage(db, st, StoragePolicy::ManagedWrite, "original")?;
            let dst = safe_join_rel_path(&st.root, orig_rel_path, false)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            (
                dst,
                Some((orig_storage_id.to_string(), orig_rel_path.to_string())),
                false,
            )
        }
        Some(ParsedRestoreTo::Vault {
            storage_id,
            rel_path,
            explicit_dir,
        }) => {
            let Some(&st) = storage_map.get(storage_id.as_str()) else {
                anyhow::bail!("destination storage '{storage_id}' not configured");
            };
            guard_storage(db, st, StoragePolicy::ManagedWrite, "destination")?;

            let existing_target = if rel_path.is_empty() {
                st.root.clone()
            } else {
                safe_join_rel_path(&st.root, rel_path, false)
                    .map_err(|e| anyhow::anyhow!("{e}"))?
            };
            if multi_target && existing_target.is_file() {
                anyhow::bail!(
                    "multiple targets require a directory destination, but '{}' is an existing file",
                    existing_target.display()
                );
            }
            let is_dir_target =
                *explicit_dir || rel_path.is_empty() || multi_target || existing_target.is_dir();

            let target_rel = if is_dir_target {
                let sub = if multi_target {
                    if multi_storage {
                        format!("{orig_storage_id}/{orig_rel_path}")
                    } else {
                        orig_rel_path.to_string()
                    }
                } else {
                    orig_basename.to_string()
                };
                if rel_path.is_empty() {
                    sub
                } else {
                    format!("{rel_path}/{sub}")
                }
            } else {
                rel_path.clone()
            };

            let dst = safe_join_rel_path(&st.root, &target_rel, false)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let alt = !(storage_id == orig_storage_id && target_rel == orig_rel_path);
            (dst, Some((storage_id.clone(), target_rel)), alt)
        }
        Some(ParsedRestoreTo::External { path, explicit_dir }) => {
            if multi_target && path.is_file() {
                anyhow::bail!(
                    "multiple targets require a directory destination, but '{}' is an existing file",
                    path.display()
                );
            }
            let is_dir_target = *explicit_dir || multi_target || path.is_dir();
            preflight_external_ancestor(path, is_dir_target)?;

            let dst = if is_dir_target {
                let sub = if multi_target {
                    if multi_storage {
                        format!("{orig_storage_id}/{orig_rel_path}")
                    } else {
                        orig_rel_path.to_string()
                    }
                } else {
                    orig_basename.to_string()
                };
                safe_join_rel_path(path, &sub, false).map_err(|e| anyhow::anyhow!("{e}"))?
            } else {
                path.clone()
            };
            (dst, None, true)
        }
    };

    let mut conflict_renamed = false;
    if rename_on_conflict && (abs_path.exists() || reserved_paths.contains(&abs_path)) {
        let base_rel = vault_target.as_ref().map(|(_, r)| r.as_str());
        let (new_abs, new_rel) =
            pick_non_conflicting_path(&abs_path, base_rel, reserved_paths)?;
        abs_path = new_abs;
        if let (Some((st_id, _)), Some(r)) = (vault_target.as_mut(), new_rel) {
            *vault_target.as_mut().unwrap() = (st_id.clone(), r);
        }
        is_alternate_dest = true;
        conflict_renamed = true;
    }

    // Final physical-path defense against nested/overlapping protected roots (e.g. `hot_test:protected-backup/...`).
    let all_storages: Vec<StorageConfig> = storage_map.values().map(|s| (*s).clone()).collect();
    assert_not_inside_protected_storage(&abs_path, &all_storages)?;

    reserved_paths.insert(abs_path.clone());

    Ok(ResolvedRestoreDest {
        abs_path,
        vault_target,
        is_alternate_dest,
        conflict_renamed,
    })
}

/// Build `VaultRestoreDest` metadata from a newly restored file on disk.
pub(crate) fn build_vault_restore_dest(
    storage_id: &str,
    rel_path: &str,
    abs_path: &Path,
    fallback_byte_size: i64,
) -> VaultRestoreDest {
    let file_name = abs_path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| rel_path.rsplit('/').next().unwrap_or(rel_path).to_string());
    let (file_stem, ext) = match file_name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && !e.is_empty() => (s.to_string(), e.to_ascii_lowercase()),
        _ => (file_name.clone(), String::new()),
    };
    let (byte_size, mtime_ns) = match std::fs::metadata(abs_path) {
        Ok(meta) => {
            let sz = meta.len() as i64;
            let mt = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos() as i64)
                .unwrap_or(0);
            (sz, mt)
        }
        Err(_) => (fallback_byte_size, 0),
    };
    VaultRestoreDest {
        storage_id: storage_id.to_string(),
        rel_path: rel_path.to_string(),
        file_name,
        file_stem,
        ext,
        byte_size,
        mtime_ns,
    }
}
