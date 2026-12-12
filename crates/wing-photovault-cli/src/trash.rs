use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{Duration as ChronoDuration, Utc};
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use serde::Serialize;
use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::copy::{safe_join_rel_path, verified_copy_file, CopyStatus};
use wing_photovault_core::model::{current_host_os, HashAlgorithm, StorageTier};
use wing_photovault_core::platform::{QUARANTINE_DIR_NAME, TRASH_DIR_NAME};
use wing_photovault_core::volume::{verify_volume_identity, VolumeCheck};
use wing_photovault_db::{
    Database, JournalEntryInput, RestoreCommitMode, TrashRecordInput, TrashRecordRow, TrashSummary,
    VaultRestoreDest,
};

use crate::{
    human_bytes, parse_hash_algo_str, refresh_summaries_with_spinner,
    resolve_storage_and_path_target, ui, ux, OutputFormat, TrashArgs,
};

const MAX_SPEC_IDS: usize = 100_000;

/// Parse a record ID specification supporting single IDs, ranges, and comma-separated lists
/// (e.g. `"12"`, `"1-5"`, `"1-3,7,10-12"`). Returns sorted, deduplicated positive IDs.
pub(crate) fn parse_id_spec(spec: &str) -> Result<Vec<i64>> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        anyhow::bail!("empty ID specification (expected e.g. `12` or `1-5,10`)");
    }
    let mut ids = BTreeSet::new();
    for part in trimmed.split(',') {
        let token = part.trim();
        if token.is_empty() {
            anyhow::bail!("empty token in ID specification `{spec}`");
        }
        if let Some((start_s, end_s)) = token.split_once('-') {
            let start: i64 = start_s
                .trim()
                .parse()
                .with_context(|| format!("invalid range start in `{token}`"))?;
            let end: i64 = end_s
                .trim()
                .parse()
                .with_context(|| format!("invalid range end in `{token}`"))?;
            if start <= 0 || end <= 0 {
                anyhow::bail!("record IDs must be positive integers in `{token}`");
            }
            if start > end {
                anyhow::bail!("invalid descending range `{token}` (start > end)");
            }
            let span = (end - start) as u64 + 1;
            if ids.len() as u64 + span > MAX_SPEC_IDS as u64 {
                anyhow::bail!(
                    "ID specification `{spec}` expands to more than {MAX_SPEC_IDS} IDs (refused)"
                );
            }
            for id in start..=end {
                ids.insert(id);
            }
        } else {
            let id: i64 = token
                .parse()
                .with_context(|| format!("invalid record ID `{token}`"))?;
            if id <= 0 {
                anyhow::bail!("record IDs must be positive integers (got `{token}`)");
            }
            ids.insert(id);
        }
    }
    if ids.is_empty() {
        anyhow::bail!("no record IDs parsed from `{spec}`");
    }
    Ok(ids.into_iter().collect())
}

pub(crate) fn compute_trash_expires_at(retention_days: u32) -> Option<String> {
    if retention_days == 0 {
        None
    } else {
        Some((Utc::now() + ChronoDuration::days(i64::from(retention_days))).to_rfc3339())
    }
}

/// Move `src` to `dst` using O(1) same-volume `fs::rename` first, falling back to hash-verified
/// copy + source removal when crossing volumes. Never overwrites an existing file at `dst`.
pub(crate) fn move_file_to_hidden_box(
    src: &Path,
    dst: &Path,
    algo: HashAlgorithm,
    expected_hash: &str,
    dry_run: bool,
) -> Result<()> {
    if dst.exists() {
        anyhow::bail!(
            "destination already exists (Fail Closed: refusing overwrite): {}",
            dst.display()
        );
    }
    if dry_run {
        return Ok(());
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    match std::fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(rename_err) => {
            // Cross-volume fallback: hash-verified copy first, delete source ONLY after verification.
            let expected_opt = if expected_hash.is_empty() {
                None
            } else {
                Some(expected_hash)
            };
            let copy_res = verified_copy_file(src, dst, algo, expected_opt, false);
            match copy_res.status {
                CopyStatus::Copied | CopyStatus::SkippedIdentical => {
                    std::fs::remove_file(src).with_context(|| {
                        format!(
                            "cross-volume copy succeeded (rename error: {rename_err}) but failed to remove source {}",
                            src.display()
                        )
                    })?;
                    Ok(())
                }
                _ => {
                    let detail = copy_res
                        .detail
                        .unwrap_or_else(|| format!("rename failed ({rename_err}) and verified copy failed"));
                    anyhow::bail!("{detail}");
                }
            }
        }
    }
}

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
            Some((st, rel)) => crate::fmt_vault_path(st, rel),
            None => self.abs_path.display().to_string(),
        }
    }
}

/// Canonicalize the nearest existing ancestor of `path` and re-attach remaining components,
/// so we can reliably detect whether a not-yet-created path falls inside a configured storage root.
fn canonicalize_nearest_existing(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut missing_tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = abs.as_path();
    loop {
        if cur.exists() {
            let mut base = std::fs::canonicalize(cur).unwrap_or_else(|_| cur.to_path_buf());
            for seg in missing_tail.into_iter().rev() {
                base.push(seg);
            }
            return base;
        }
        match (cur.file_name(), cur.parent()) {
            (Some(name), Some(parent)) => {
                missing_tail.push(name.to_os_string());
                cur = parent;
            }
            _ => return abs,
        }
    }
}

/// Check whether two paths refer to the exact same file on disk (handling Windows case-insensitivity,
/// relative paths, `\\?\` prefixes, and symlink/junction aliases).
pub(crate) fn paths_refer_to_same_file(a: &Path, b: &Path) -> bool {
    if let (Ok(ca), Ok(cb)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        return ca == cb;
    }
    canonicalize_nearest_existing(a) == canonicalize_nearest_existing(b)
}

/// Fail-Closed guard: ensure `abs_path` does not fall inside ANY configured protected storage
/// (`read_only`, `external`, or `tier = "backup"`), regardless of storage declaration order
/// or nested/overlapping roots.
pub(crate) fn assert_not_inside_protected_storage(
    abs_path: &Path,
    storages: &[StorageConfig],
) -> Result<()> {
    let probe_canon = canonicalize_nearest_existing(abs_path);
    for st in storages {
        if st.allows_mutation() && st.tier != StorageTier::Backup {
            continue;
        }
        let root_canon = canonicalize_nearest_existing(&st.root);
        if probe_canon.strip_prefix(&root_canon).is_ok() {
            anyhow::bail!(
                "refusing to restore into protected storage '{}' (tier={}, access_mode={}, backup_mode={}; Fail Closed)",
                st.id,
                st.tier,
                st.access_mode,
                st.backup_mode
            );
        }
    }
    Ok(())
}

/// Verify that a storage is writable, online, and passes `.wing-volume-id` identity checks.
fn verify_storage_writable_and_identity(
    db: &Database,
    st: &StorageConfig,
    role_label: &str,
) -> Result<()> {
    if !st.allows_mutation() {
        anyhow::bail!(
            "{role_label} storage '{}' is read-only or external (Fail Closed)",
            st.id
        );
    }
    if !st.root.is_dir() {
        anyhow::bail!(
            "{role_label} storage '{}' is offline/inaccessible ({}; Fail Closed)",
            st.id,
            st.root.display()
        );
    }
    let expected_vid = st
        .volume_id
        .clone()
        .or_else(|| db.get_storage_volume_id(&st.id).ok().flatten());
    match verify_volume_identity(&st.root, expected_vid.as_deref()) {
        VolumeCheck::Matched(_) | VolumeCheck::Unconstrained { .. } => Ok(()),
        VolumeCheck::MissingMarker { expected } => anyhow::bail!(
            "{role_label} storage '{}' is missing .wing-volume-id marker (expected '{}'; Fail Closed)",
            st.id,
            expected
        ),
        VolumeCheck::Mismatch { expected, found } => anyhow::bail!(
            "{role_label} storage '{}' volume_id mismatch (expected '{}', found '{}'; Fail Closed)",
            st.id,
            expected,
            found
        ),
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
            let is_protected = !st.allows_mutation() || st.tier == StorageTier::Backup;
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
            if !st.allows_mutation() || st.tier == StorageTier::Backup || !st.root.is_dir() {
                anyhow::bail!("original storage '{orig_storage_id}' is offline, backup, or read-only (Fail Closed)");
            }
            let expected_vid = st
                .volume_id
                .clone()
                .or_else(|| db.get_storage_volume_id(&st.id).ok().flatten());
            if !verify_volume_identity(&st.root, expected_vid.as_deref()).is_ok() {
                anyhow::bail!("original storage '{orig_storage_id}' volume_id check failed (Fail Closed)");
            }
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
            if !st.allows_mutation() || st.tier == StorageTier::Backup {
                anyhow::bail!(
                    "refusing to restore into protected storage '{}' (tier={}, access_mode={}, backup_mode={}; Fail Closed)",
                    st.id,
                    st.tier,
                    st.access_mode,
                    st.backup_mode
                );
            }
            if !st.root.is_dir() {
                anyhow::bail!(
                    "destination storage '{}' is offline/inaccessible ({}; Fail Closed)",
                    st.id,
                    st.root.display()
                );
            }
            let expected_vid = st
                .volume_id
                .clone()
                .or_else(|| db.get_storage_volume_id(&st.id).ok().flatten());
            if !verify_volume_identity(&st.root, expected_vid.as_deref()).is_ok() {
                anyhow::bail!(
                    "destination storage '{}' volume_id check failed (Fail Closed)",
                    st.id
                );
            }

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

#[derive(Debug, Clone, Serialize)]
struct TrashListReport {
    expired_only: bool,
    retention_days: u32,
    auto_clean: bool,
    summary: TrashSummary,
    items: Vec<TrashRecordRow>,
}

#[derive(Debug, Clone, Serialize)]
struct TrashActionItemResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    trash_record_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    quarantine_record_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    asset_id: Option<i64>,
    storage_id: String,
    rel_path: String,
    byte_size: u64,
    is_last_copy: bool,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct TrashActionReport {
    action: String,
    dry_run: bool,
    matched: usize,
    succeeded: usize,
    would_apply: usize,
    last_copy_count: usize,
    skipped: usize,
    errors: usize,
    total_bytes: u64,
    #[serde(skip_serializing_if = "is_zero_u64")]
    deleted_orphan_assets: u64,
    #[serde(skip_serializing_if = "is_zero_u64")]
    deleted_orphan_contents: u64,
    items: Vec<TrashActionItemResult>,
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

fn print_trash_action_report(report: &TrashActionReport, format: OutputFormat) -> Result<()> {
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(report)?),
        OutputFormat::Jsonl => {
            for item in &report.items {
                println!("{}", serde_json::to_string(item)?);
            }
        }
        OutputFormat::Text => {
            let mut pager = ui::Pager::new();
            let prefix = if report.dry_run {
                format!("{} ", ui::badge("dry-run"))
            } else {
                String::new()
            };
            pager.line(format!(
                "{prefix}{}  ({})",
                ui::header(&format!("Trash ({})", report.action)),
                ui::accent(&human_bytes(report.total_bytes))
            ))?;
            pager.line(ui::dim(&format!(
                "  matched={}  succeeded={}  would_apply={}  last_copy={}  skipped={}  errors={}",
                report.matched,
                report.succeeded,
                report.would_apply,
                report.last_copy_count,
                report.skipped,
                report.errors
            )))?;
            if report.deleted_orphan_assets > 0 || report.deleted_orphan_contents > 0 {
                pager.line(ui::dim(&format!(
                    "  orphan cleanup: assets={}  contents={}",
                    report.deleted_orphan_assets, report.deleted_orphan_contents
                )))?;
            }
            for item in &report.items {
                let tid = item
                    .trash_record_id
                    .map(|id| format!(" {}", ui::accent(&format!("t#{id}"))))
                    .unwrap_or_default();
                let qid = item
                    .quarantine_record_id
                    .map(|id| format!(" {}", ui::accent(&format!("q#{id}"))))
                    .unwrap_or_default();
                let warn_tag = if item.is_last_copy {
                    format!(" {}", ui::badge("LAST-COPY"))
                } else {
                    String::new()
                };
                if !pager.line(format!(
                    "  - {}{}{} {} {}{}",
                    ui::badge_padded(&item.status, 17),
                    tid,
                    qid,
                    ui::path(&crate::fmt_vault_path(&item.storage_id, &item.rel_path)),
                    ui::dim(&format!("({})", human_bytes(item.byte_size))),
                    warn_tag,
                ))? {
                    break;
                }
                if let Some(detail) = item.detail.as_deref() {
                    if !pager.line(ui::dim(&format!("      -> {detail}")))? {
                        break;
                    }
                }
            }
        }
    }
    if !report.dry_run && report.errors > 0 {
        anyhow::bail!(
            "trash ({}) finished with {} error(s) (see report above)",
            report.action,
            report.errors
        );
    }
    Ok(())
}

pub(crate) fn cmd_trash(
    config_path: &Path,
    args: &TrashArgs,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let has_mutation = args.put
        || args.restore.is_some()
        || args.restore_all
        || args.quarantine.is_some()
        || args.quarantine_all
        || args.delete.is_some()
        || args.clean;
    if args.list && has_mutation {
        anyhow::bail!(
            "cannot combine `--list` with `--put`, `--restore`, `--restore-all`, `--quarantine`, `--quarantine-all`, `--delete`, or `--clean`"
        );
    }
    if (args.to.is_some() || args.rename_on_conflict)
        && !(args.restore.is_some() || args.restore_all)
    {
        anyhow::bail!(
            "`--to` and `--rename-on-conflict` require `--restore <SPEC>` or `--restore-all`"
        );
    }
    if args.put {
        return cmd_trash_put(config_path, args, quiet, format);
    }
    if args.restore.is_some() || args.restore_all {
        return cmd_trash_restore(
            config_path,
            args.restore.as_deref(),
            args.restore_all,
            args.to.as_deref(),
            args.rename_on_conflict,
            args.dry_run,
            args.yes,
            quiet,
            format,
        );
    }
    if args.quarantine.is_some() || args.quarantine_all {
        return cmd_trash_to_quarantine(
            config_path,
            args.quarantine.as_deref(),
            args.quarantine_all,
            args.dry_run,
            args.yes,
            quiet,
            format,
        );
    }
    if args.delete.is_some() || args.clean {
        return cmd_trash_purge(
            config_path,
            args.delete.as_deref(),
            args.clean,
            args.expired,
            args.dry_run,
            args.yes,
            quiet,
            format,
        );
    }
    cmd_trash_list(config_path, args.expired, args.limit, format)
}

fn cmd_trash_list(
    config_path: &Path,
    expired_only: bool,
    limit: usize,
    format: OutputFormat,
) -> Result<()> {
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }
    let db = Database::open_read_only(&cfg.general.db_path)?;
    let now = Utc::now().to_rfc3339();
    let summary = db.trash_summary(&now)?;
    let items = db.list_trash_records(
        true,
        expired_only,
        &now,
        (limit > 0).then_some(limit),
    )?;
    let report = TrashListReport {
        expired_only,
        retention_days: cfg.trash.retention_days,
        auto_clean: cfg.trash.auto_clean,
        summary,
        items,
    };

    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        OutputFormat::Jsonl => {
            for item in &report.items {
                println!("{}", serde_json::to_string(item)?);
            }
        }
        OutputFormat::Text => {
            if report.items.is_empty() {
                if expired_only {
                    println!("No expired files in trash.");
                } else {
                    println!("Trash is empty.");
                }
                return Ok(());
            }
            let mut pager = ui::Pager::new();
            pager.line(format!(
                "{}: {} file(s) ({})",
                ui::header("Trash"),
                ui::accent(&report.summary.trashed_count.to_string()),
                ui::accent(&human_bytes(report.summary.trashed_bytes)),
            ))?;
            pager.line(ui::dim(&format!(
                "  expired={} ({})  last_copy={}  retention={}d  auto_clean={}",
                report.summary.expired_count,
                human_bytes(report.summary.expired_bytes),
                report.summary.last_copy_count,
                report.retention_days,
                report.auto_clean
            )))?;
            if report.summary.expired_count > 0 {
                pager.line(format!(
                    "  {} 保持期限超過のファイルが {} 件（{}）あります → `wingpv trash --clean --expired -n` で確認できます",
                    ui::badge("!"),
                    report.summary.expired_count,
                    human_bytes(report.summary.expired_bytes)
                ))?;
            }
            for r in &report.items {
                let is_exp = r
                    .expires_at
                    .as_deref()
                    .map(|e| e <= now.as_str())
                    .unwrap_or(false);
                let mut tags = Vec::new();
                if is_exp {
                    tags.push(ui::badge("EXPIRED"));
                }
                if r.is_last_copy {
                    tags.push(ui::badge("LAST-COPY"));
                }
                let tag_str = if tags.is_empty() {
                    String::new()
                } else {
                    format!(" {}", tags.join(" "))
                };
                let exp_str = r
                    .expires_at
                    .as_deref()
                    .map(|e| e.get(..10).unwrap_or(e))
                    .unwrap_or("none");
                if !pager.line(format!(
                    "  - {} {}{}",
                    ui::accent(&format!("#{}", r.id)),
                    ui::badge(&r.reason),
                    tag_str
                ))? {
                    break;
                }
                if !pager.line(format!(
                    "      {} {}",
                    ui::path(&crate::fmt_vault_path(&r.orig_storage_id, &r.orig_rel_path)),
                    ui::dim(&format!(
                        "({}, expires={})",
                        human_bytes(r.byte_size.max(0) as u64),
                        exp_str
                    )),
                ))? {
                    break;
                }
                if !pager.line(ui::dim(&format!("      -> {}", r.trash_path)))? {
                    break;
                }
            }
        }
    }
    Ok(())
}

fn cmd_trash_put(
    config_path: &Path,
    args: &TrashArgs,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let (resolved_storage, resolved_path) = resolve_storage_and_path_target(
        config_path,
        args.target.as_deref(),
        None,
        None,
    )?;

    if args.file_ids.is_empty() && args.asset_ids.is_empty() && resolved_path.is_none() {
        anyhow::bail!(
            "specify at least one target for `trash --put`: `<storage:rel_path>`, `--file-id <ID>`, or `--asset-id <ID>`"
        );
    }
    let storage_and_path = match (resolved_storage.as_deref(), resolved_path.as_deref()) {
        (Some(st), Some(p)) => Some((st, p)),
        (None, Some(_)) => anyhow::bail!("--path requires --storage <STORAGE_ID>"),
        _ => None,
    };

    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let mut db = if args.dry_run {
        Database::open_read_only(&cfg.general.db_path)?
    } else {
        let db = Database::open(&cfg.general.db_path)?;
        db.upsert_host(&cfg.host.id, &cfg.host.name, current_host_os())?;
        db
    };

    let candidates = db.resolve_delete_candidates(
        &args.file_ids,
        &args.asset_ids,
        storage_and_path,
        if storage_and_path.is_some() {
            None
        } else {
            resolved_storage.as_deref()
        },
    )?;

    if candidates.is_empty() {
        anyhow::bail!("no matching catalog files found to move to trash");
    }

    let storage_map: HashMap<&str, &StorageConfig> =
        cfg.storages.iter().map(|s| (s.id.as_str(), s)).collect();
    let explicit_file_ids: HashSet<i64> = args.file_ids.iter().copied().collect();

    struct ActionablePut<'a> {
        cand: wing_photovault_db::DeleteCandidateRow,
        storage: &'a StorageConfig,
        abs_path: PathBuf,
        is_last_copy: bool,
    }

    let mut actionable: Vec<ActionablePut<'_>> = Vec::new();
    let mut skipped_items: Vec<TrashActionItemResult> = Vec::new();
    let mut verified_storages: HashSet<String> = HashSet::new();

    for cand in candidates {
        let is_explicit =
            explicit_file_ids.contains(&cand.file_id) || storage_and_path.is_some();

        let Some(&st) = storage_map.get(cand.storage_id.as_str()) else {
            anyhow::bail!(
                "storage '{}' for file #{} is not configured in {} (Fail Closed)",
                cand.storage_id,
                cand.file_id,
                config_path.display()
            );
        };

        // Non-negotiable invariant: NEVER touch read_only, external backup, or backup tier storages.
        if !st.allows_mutation() || st.tier == StorageTier::Backup {
            if is_explicit {
                anyhow::bail!(
                    "refusing to trash file #{} ({}): storage '{}' is protected (tier={}, access_mode={}, backup_mode={})",
                    cand.file_id,
                    crate::fmt_vault_path(&cand.storage_id, &cand.rel_path),
                    st.id,
                    st.tier,
                    st.access_mode,
                    st.backup_mode
                );
            }
            skipped_items.push(TrashActionItemResult {
                trash_record_id: None,
                quarantine_record_id: None,
                file_id: Some(cand.file_id),
                asset_id: cand.asset_id,
                storage_id: cand.storage_id,
                rel_path: cand.rel_path,
                byte_size: cand.byte_size.max(0) as u64,
                is_last_copy: false,
                status: "skipped_protected".into(),
                detail: Some(format!(
                    "protected storage (tier={}, access_mode={}, backup_mode={})",
                    st.tier, st.access_mode, st.backup_mode
                )),
            });
            continue;
        }

        if cand.presence != "present" {
            skipped_items.push(TrashActionItemResult {
                trash_record_id: None,
                quarantine_record_id: None,
                file_id: Some(cand.file_id),
                asset_id: cand.asset_id,
                storage_id: cand.storage_id,
                rel_path: cand.rel_path,
                byte_size: cand.byte_size.max(0) as u64,
                is_last_copy: false,
                status: "skipped_not_present".into(),
                detail: Some(format!(
                    "presence='{}' (use `wingpv missing --prune` for DB-only cleanup)",
                    cand.presence
                )),
            });
            continue;
        }

        if !st.root.is_dir() {
            anyhow::bail!(
                "storage '{}' is offline/inaccessible ({}); refusing trash --put (Fail Closed)",
                st.id,
                st.root.display()
            );
        }

        if verified_storages.insert(st.id.clone()) {
            let expected_vid = st
                .volume_id
                .clone()
                .or_else(|| db.get_storage_volume_id(&st.id).ok().flatten());
            match verify_volume_identity(&st.root, expected_vid.as_deref()) {
                VolumeCheck::Matched(_) | VolumeCheck::Unconstrained { .. } => {}
                VolumeCheck::MissingMarker { expected } => {
                    anyhow::bail!(
                        "storage '{}' is missing .wing-volume-id marker (expected '{}'); refusing trash --put (Fail Closed)",
                        st.id,
                        expected
                    );
                }
                VolumeCheck::Mismatch { expected, found } => {
                    anyhow::bail!(
                        "storage '{}' has wrong volume mounted (expected '{}', found '{}'); refusing trash --put (Fail Closed)",
                        st.id,
                        expected,
                        found
                    );
                }
            }
        }

        let abs_path = safe_join_rel_path(&st.root, &cand.rel_path, false)
            .map_err(|e| anyhow::anyhow!("unsafe path for file #{}: {e}", cand.file_id))?;

        match std::fs::symlink_metadata(&abs_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    anyhow::bail!(
                        "refusing to trash symlink at {} (Fail Closed)",
                        abs_path.display()
                    );
                }
                if !meta.is_file() {
                    anyhow::bail!(
                        "refusing to trash non-regular file at {} (Fail Closed)",
                        abs_path.display()
                    );
                }
            }
            Err(err) => {
                anyhow::bail!(
                    "target file does not exist on disk ({}): {err}",
                    abs_path.display()
                );
            }
        }

        actionable.push(ActionablePut {
            cand,
            storage: st,
            abs_path,
            is_last_copy: false,
        });
    }

    let mut targeted_per_content: HashMap<i64, i64> = HashMap::new();
    for item in &actionable {
        if let Some(cid) = item.cand.content_id {
            *targeted_per_content.entry(cid).or_insert(0) += 1;
        }
    }
    let mut last_copy_count = 0usize;
    for item in &mut actionable {
        let targeted = item
            .cand
            .content_id
            .and_then(|cid| targeted_per_content.get(&cid).copied())
            .unwrap_or(1);
        let remaining = item.cand.total_present_copies_of_content - targeted;
        if remaining <= 0 {
            item.is_last_copy = true;
            last_copy_count += 1;
        }
    }

    let total_bytes: u64 = actionable
        .iter()
        .map(|a| a.cand.byte_size.max(0) as u64)
        .sum();
    let mut report = TrashActionReport {
        action: "put".into(),
        dry_run: args.dry_run,
        matched: actionable.len() + skipped_items.len(),
        succeeded: 0,
        would_apply: 0,
        last_copy_count,
        skipped: skipped_items.len(),
        errors: 0,
        total_bytes: 0,
        deleted_orphan_assets: 0,
        deleted_orphan_contents: 0,
        items: skipped_items,
    };

    if args.dry_run {
        for item in &actionable {
            let sz = item.cand.byte_size.max(0) as u64;
            let blocked_last_copy = item.is_last_copy && !args.allow_last_copy;
            if blocked_last_copy {
                report.skipped += 1;
            } else {
                report.would_apply += 1;
                report.total_bytes += sz;
            }
            report.items.push(TrashActionItemResult {
                trash_record_id: None,
                quarantine_record_id: None,
                file_id: Some(item.cand.file_id),
                asset_id: item.cand.asset_id,
                storage_id: item.cand.storage_id.clone(),
                rel_path: item.cand.rel_path.clone(),
                byte_size: sz,
                is_last_copy: item.is_last_copy,
                status: if blocked_last_copy {
                    "blocked_last_copy".into()
                } else {
                    "would_trash".into()
                },
                detail: if blocked_last_copy {
                    Some(
                        "LAST REMAINING COPY in catalog — would be REFUSED without --allow-last-copy"
                            .into(),
                    )
                } else if item.is_last_copy {
                    Some(format!(
                        "LAST REMAINING COPY (--allow-last-copy set) — O(1) rename -> {}/{TRASH_DIR_NAME}/...",
                        item.storage.root.display()
                    ))
                } else {
                    Some(format!(
                        "O(1) rename -> {}/{TRASH_DIR_NAME}/...",
                        item.storage.root.display()
                    ))
                },
            });
        }
        return print_trash_action_report(&report, format);
    }

    if actionable.is_empty() {
        return print_trash_action_report(&report, format);
    }

    if last_copy_count > 0 && !args.allow_last_copy {
        anyhow::bail!(
            "refusing to move {last_copy_count} LAST-COPY file(s) into trash without `--allow-last-copy` (preview with `-n` first)"
        );
    }

    if !args.yes {
        let prompt = if last_copy_count > 0 {
            format!(
                "警告: カタログ内で最後の 1 コピーとなる {last_copy_count} 件を含む計 {} 件（{}）をゴミ箱（.wing-photovault-trash）へ移動しますか？",
                actionable.len(),
                human_bytes(total_bytes)
            )
        } else {
            format!(
                "管理対象ファイル {} 件（{}）をゴミ箱（.wing-photovault-trash）へ移動しますか？",
                actionable.len(),
                human_bytes(total_bytes)
            )
        };
        if !ux::confirm_yes_no(&prompt)? {
            println!("ゴミ箱への移動をキャンセルしました。");
            return Ok(());
        }
    }

    let op_stamp = Utc::now().format("%Y%m%dT%H%M%S_%3f").to_string();
    let op_group_id = format!("trash-put-{}", Utc::now().timestamp_millis());
    let expires_at = compute_trash_expires_at(cfg.trash.retention_days);

    for item in actionable {
        let content_id = match item.cand.content_id {
            Some(cid) => cid,
            None => {
                report.errors += 1;
                report.items.push(TrashActionItemResult {
                    trash_record_id: None,
                    quarantine_record_id: None,
                    file_id: Some(item.cand.file_id),
                    asset_id: item.cand.asset_id,
                    storage_id: item.cand.storage_id,
                    rel_path: item.cand.rel_path,
                    byte_size: item.cand.byte_size.max(0) as u64,
                    is_last_copy: item.is_last_copy,
                    status: "error".into(),
                    detail: Some("missing content_id in catalog (run `wingpv scan` first)".into()),
                });
                continue;
            }
        };
        let hash_algo_str = item
            .cand
            .hash_algo
            .clone()
            .unwrap_or_else(|| "blake3".to_string());
        let hash_hex = item.cand.hash_hex.clone().unwrap_or_default();
        let algo = parse_hash_algo_str(&hash_algo_str);

        let trash_box_root = item.storage.root.join(TRASH_DIR_NAME);
        let trash_rel = format!("{op_stamp}/{}", item.cand.rel_path);
        let trash_abs = match safe_join_rel_path(&trash_box_root, &trash_rel, false) {
            Ok(p) => p,
            Err(err) => {
                report.errors += 1;
                report.items.push(TrashActionItemResult {
                    trash_record_id: None,
                    quarantine_record_id: None,
                    file_id: Some(item.cand.file_id),
                    asset_id: item.cand.asset_id,
                    storage_id: item.cand.storage_id,
                    rel_path: item.cand.rel_path,
                    byte_size: item.cand.byte_size.max(0) as u64,
                    is_last_copy: item.is_last_copy,
                    status: "error".into(),
                    detail: Some(err),
                });
                continue;
            }
        };
        let trash_abs_str = trash_abs.to_string_lossy().into_owned();

        let jid = db.insert_journal_entry(&JournalEntryInput {
            op_group_id: op_group_id.clone(),
            op_type: "trash_put".to_string(),
            state: "planned".to_string(),
            host_id: Some(cfg.host.id.clone()),
            asset_id: item.cand.asset_id,
            file_id: Some(item.cand.file_id),
            src_storage_id: Some(item.storage.id.clone()),
            src_rel_path: Some(item.cand.rel_path.clone()),
            dst_storage_id: Some(item.storage.id.clone()),
            dst_rel_path: Some(trash_abs_str.clone()),
            expected_algo: Some(hash_algo_str.clone()),
            expected_hash: (!hash_hex.is_empty()).then_some(hash_hex.clone()),
            actual_hash: None,
            byte_size: Some(item.cand.byte_size),
            error_message: item
                .is_last_copy
                .then(|| "last_copy_confirmed".to_string()),
        })?;

        match move_file_to_hidden_box(&item.abs_path, &trash_abs, algo, &hash_hex, false) {
            Ok(()) => {
                let tid = db.commit_trash_record(
                    &TrashRecordInput {
                        file_id: item.cand.file_id,
                        asset_id: item.cand.asset_id,
                        content_id,
                        orig_storage_id: item.cand.storage_id.clone(),
                        orig_rel_path: item.cand.rel_path.clone(),
                        orig_role: item.cand.role.clone(),
                        trash_path: trash_abs_str,
                        hash_algo: hash_algo_str,
                        hash_hex,
                        byte_size: item.cand.byte_size,
                        reason: "user_put".to_string(),
                        is_last_copy: item.is_last_copy,
                        expires_at: expires_at.clone(),
                    },
                    Some(jid),
                )?;
                let sz = item.cand.byte_size.max(0) as u64;
                report.succeeded += 1;
                report.total_bytes += sz;
                report.items.push(TrashActionItemResult {
                    trash_record_id: Some(tid),
                    quarantine_record_id: None,
                    file_id: Some(item.cand.file_id),
                    asset_id: item.cand.asset_id,
                    storage_id: item.cand.storage_id,
                    rel_path: item.cand.rel_path,
                    byte_size: sz,
                    is_last_copy: item.is_last_copy,
                    status: "trashed".into(),
                    detail: None,
                });
            }
            Err(err) => {
                let msg = format!("{err}");
                let _ = db.update_journal_state(jid, "failed", None, Some(&msg));
                report.errors += 1;
                report.items.push(TrashActionItemResult {
                    trash_record_id: None,
                    quarantine_record_id: None,
                    file_id: Some(item.cand.file_id),
                    asset_id: item.cand.asset_id,
                    storage_id: item.cand.storage_id,
                    rel_path: item.cand.rel_path,
                    byte_size: item.cand.byte_size.max(0) as u64,
                    is_last_copy: item.is_last_copy,
                    status: "error".into(),
                    detail: Some(msg),
                });
            }
        }
    }

    if report.succeeded > 0 {
        refresh_summaries_with_spinner(&db, quiet);
    }

    print_trash_action_report(&report, format)
}

#[allow(clippy::too_many_arguments)]
fn cmd_trash_restore(
    config_path: &Path,
    spec: Option<&str>,
    all: bool,
    to_dest: Option<&str>,
    rename_on_conflict: bool,
    dry_run: bool,
    yes: bool,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let parsed_to = to_dest
        .map(|raw| parse_restore_to_spec(raw, &cfg))
        .transpose()?;

    let mut db = if dry_run {
        Database::open_read_only(&cfg.general.db_path)?
    } else {
        let db = Database::open(&cfg.general.db_path)?;
        db.upsert_host(&cfg.host.id, &cfg.host.name, current_host_os())?;
        db
    };

    let now = Utc::now().to_rfc3339();
    let targets = if all {
        db.list_trash_records(true, false, &now, None)?
    } else {
        let ids = parse_id_spec(spec.unwrap())?;
        let mut selected = Vec::with_capacity(ids.len());
        for tid in ids {
            match db.get_trash_record(tid)? {
                Some(r) if r.status == "trashed" => selected.push(r),
                Some(r) => anyhow::bail!("trash record #{tid} is already '{}'", r.status),
                None => anyhow::bail!("trash record #{tid} not found"),
            }
        }
        selected
    };

    if !dry_run && !yes && !targets.is_empty() && matches!(format, OutputFormat::Text) {
        let total_bytes: u64 = targets.iter().map(|r| r.byte_size.max(0) as u64).sum();
        let prompt = match to_dest {
            Some(dest) => format!(
                "ゴミ箱のファイル {} 件（{}）を指定先 `{dest}` へ復元しますか？",
                targets.len(),
                human_bytes(total_bytes)
            ),
            None => format!(
                "ゴミ箱のファイル {} 件（{}）を元の場所へ復元しますか？",
                targets.len(),
                human_bytes(total_bytes)
            ),
        };
        if !ux::confirm_yes_no(&prompt)? {
            println!("復元をキャンセルしました。");
            return Ok(());
        }
    }

    let storage_map: HashMap<&str, &StorageConfig> =
        cfg.storages.iter().map(|s| (s.id.as_str(), s)).collect();
    let multi_target = all || targets.len() > 1;
    let multi_storage = targets
        .iter()
        .map(|r| r.orig_storage_id.as_str())
        .collect::<HashSet<_>>()
        .len()
        > 1;
    let mut reserved_paths: HashSet<PathBuf> = HashSet::new();
    let op_group_id = format!("trash-restore-{}", Utc::now().timestamp_millis());
    let mut report = TrashActionReport {
        action: "restore".into(),
        dry_run,
        matched: targets.len(),
        succeeded: 0,
        would_apply: 0,
        last_copy_count: targets.iter().filter(|r| r.is_last_copy).count(),
        skipped: 0,
        errors: 0,
        total_bytes: 0,
        deleted_orphan_assets: 0,
        deleted_orphan_contents: 0,
        items: Vec::new(),
    };

    let pb = if dry_run || quiet || targets.is_empty() {
        ProgressBar::hidden()
    } else {
        let bar = ProgressBar::with_draw_target(
            Some(targets.len() as u64),
            ProgressDrawTarget::stderr(),
        );
        bar.set_style(
            ProgressStyle::with_template(
                "{spinner:.cyan} {msg} [{pos}/{len}] ({elapsed_precise})",
            )
            .unwrap_or_else(|_| ProgressStyle::default_bar()),
        );
        bar.set_message("ゴミ箱から復元中...");
        bar.enable_steady_tick(std::time::Duration::from_millis(120));
        bar
    };

    for rec in targets {
        pb.inc(1);
        let sz = rec.byte_size.max(0) as u64;
        let resolved = match resolve_single_restore_dest(
            &db,
            &storage_map,
            &rec.orig_storage_id,
            &rec.orig_rel_path,
            parsed_to.as_ref(),
            multi_target,
            multi_storage,
            rename_on_conflict,
            &mut reserved_paths,
        ) {
            Ok(r) => r,
            Err(err) => {
                report.errors += 1;
                report.items.push(TrashActionItemResult {
                    trash_record_id: Some(rec.id),
                    quarantine_record_id: None,
                    file_id: rec.file_id,
                    asset_id: rec.asset_id,
                    storage_id: rec.orig_storage_id,
                    rel_path: rec.orig_rel_path,
                    byte_size: sz,
                    is_last_copy: rec.is_last_copy,
                    status: "error".into(),
                    detail: Some(err.to_string()),
                });
                continue;
            }
        };

        let src_trash = PathBuf::from(&rec.trash_path);
        if !src_trash.is_file() {
            report.errors += 1;
            report.items.push(TrashActionItemResult {
                trash_record_id: Some(rec.id),
                quarantine_record_id: None,
                file_id: rec.file_id,
                asset_id: rec.asset_id,
                storage_id: rec.orig_storage_id,
                rel_path: rec.orig_rel_path,
                byte_size: sz,
                is_last_copy: rec.is_last_copy,
                status: "error".into(),
                detail: Some(format!("trashed file missing on disk: {}", src_trash.display())),
            });
            continue;
        }
        let algo = parse_hash_algo_str(&rec.hash_algo);
        let dest_detail = if resolved.is_alternate_dest {
            let mut note = format!("-> {}", resolved.display_label());
            if resolved.vault_target.is_none() {
                note.push_str(" (external)");
            }
            if resolved.conflict_renamed {
                note.push_str(" (renamed on conflict)");
            }
            Some(note)
        } else {
            None
        };

        if dry_run {
            match move_file_to_hidden_box(
                &src_trash,
                &resolved.abs_path,
                algo,
                &rec.hash_hex,
                true,
            ) {
                Ok(()) => {
                    report.would_apply += 1;
                    report.total_bytes += sz;
                    report.items.push(TrashActionItemResult {
                        trash_record_id: Some(rec.id),
                        quarantine_record_id: None,
                        file_id: rec.file_id,
                        asset_id: rec.asset_id,
                        storage_id: rec.orig_storage_id,
                        rel_path: rec.orig_rel_path,
                        byte_size: sz,
                        is_last_copy: rec.is_last_copy,
                        status: "would_restore".into(),
                        detail: dest_detail,
                    });
                }
                Err(err) => {
                    report.errors += 1;
                    report.items.push(TrashActionItemResult {
                        trash_record_id: Some(rec.id),
                        quarantine_record_id: None,
                        file_id: rec.file_id,
                        asset_id: rec.asset_id,
                        storage_id: rec.orig_storage_id,
                        rel_path: rec.orig_rel_path,
                        byte_size: sz,
                        is_last_copy: rec.is_last_copy,
                        status: "error".into(),
                        detail: Some(err.to_string()),
                    });
                }
            }
            continue;
        }

        let (dst_storage_id, dst_rel_path) = match &resolved.vault_target {
            Some((st_id, rel)) => (Some(st_id.clone()), Some(rel.clone())),
            None => (None, Some(resolved.abs_path.to_string_lossy().into_owned())),
        };
        let jid = db.insert_journal_entry(&JournalEntryInput {
            op_group_id: op_group_id.clone(),
            op_type: "trash_restore".to_string(),
            state: "planned".to_string(),
            host_id: Some(cfg.host.id.clone()),
            asset_id: rec.asset_id,
            file_id: rec.file_id,
            src_storage_id: Some(rec.orig_storage_id.clone()),
            src_rel_path: Some(rec.trash_path.clone()),
            dst_storage_id,
            dst_rel_path,
            expected_algo: Some(rec.hash_algo.clone()),
            expected_hash: (!rec.hash_hex.is_empty()).then_some(rec.hash_hex.clone()),
            actual_hash: None,
            byte_size: Some(rec.byte_size),
            error_message: None,
        })?;

        match move_file_to_hidden_box(
            &src_trash,
            &resolved.abs_path,
            algo,
            &rec.hash_hex,
            false,
        ) {
            Ok(()) => {
                let commit_mode = if !resolved.is_alternate_dest {
                    RestoreCommitMode::Original
                } else if let Some((dst_st, dst_rel)) = &resolved.vault_target {
                    RestoreCommitMode::VaultPath(build_vault_restore_dest(
                        dst_st,
                        dst_rel,
                        &resolved.abs_path,
                        rec.byte_size,
                    ))
                } else {
                    RestoreCommitMode::External
                };
                let restored_fid = db.commit_trash_restore_ex(rec.id, &commit_mode, Some(jid))?;
                report.succeeded += 1;
                report.total_bytes += sz;
                report.items.push(TrashActionItemResult {
                    trash_record_id: Some(rec.id),
                    quarantine_record_id: None,
                    file_id: restored_fid.or(rec.file_id),
                    asset_id: rec.asset_id,
                    storage_id: rec.orig_storage_id,
                    rel_path: rec.orig_rel_path,
                    byte_size: sz,
                    is_last_copy: rec.is_last_copy,
                    status: "restored".into(),
                    detail: dest_detail,
                });
            }
            Err(err) => {
                let msg = format!("{err}");
                let _ = db.update_journal_state(jid, "failed", None, Some(&msg));
                report.errors += 1;
                report.items.push(TrashActionItemResult {
                    trash_record_id: Some(rec.id),
                    quarantine_record_id: None,
                    file_id: rec.file_id,
                    asset_id: rec.asset_id,
                    storage_id: rec.orig_storage_id,
                    rel_path: rec.orig_rel_path,
                    byte_size: sz,
                    is_last_copy: rec.is_last_copy,
                    status: "error".into(),
                    detail: Some(msg),
                });
            }
        }
    }
    pb.finish_and_clear();

    if report.succeeded > 0 {
        refresh_summaries_with_spinner(&db, quiet);
    }

    print_trash_action_report(&report, format)
}

#[allow(clippy::too_many_arguments)]
fn cmd_trash_purge(
    config_path: &Path,
    delete_spec: Option<&str>,
    clean: bool,
    expired_only: bool,
    dry_run: bool,
    yes: bool,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let mut db = if dry_run {
        Database::open_read_only(&cfg.general.db_path)?
    } else {
        let db = Database::open(&cfg.general.db_path)?;
        db.upsert_host(&cfg.host.id, &cfg.host.name, current_host_os())?;
        db
    };

    let now = Utc::now().to_rfc3339();
    let targets = if let Some(spec) = delete_spec {
        let ids = parse_id_spec(spec)?;
        let mut selected = Vec::with_capacity(ids.len());
        for tid in ids {
            match db.get_trash_record(tid)? {
                Some(r) if r.status == "trashed" => selected.push(r),
                Some(r) => anyhow::bail!("trash record #{tid} is already '{}'", r.status),
                None => anyhow::bail!("trash record #{tid} not found"),
            }
        }
        selected
    } else if clean {
        db.list_trash_records(true, expired_only, &now, None)?
    } else {
        Vec::new()
    };

    let last_copy_count = targets.iter().filter(|r| r.is_last_copy).count();
    let total_bytes: u64 = targets.iter().map(|r| r.byte_size.max(0) as u64).sum();

    if !dry_run && !yes && !targets.is_empty() && matches!(format, OutputFormat::Text) {
        let scope = if expired_only {
            "保持期限超過のゴミ箱ファイル"
        } else {
            "ゴミ箱ファイル"
        };
        let warn = if last_copy_count > 0 {
            format!("（うち LAST COPY {last_copy_count} 件を含む）")
        } else {
            String::new()
        };
        if !ux::confirm_yes_no(&format!(
            "{scope} {} 件（{}）{}をディスクと DB から完全削除しますか？（取り消し不可）",
            targets.len(),
            human_bytes(total_bytes),
            warn
        ))? {
            println!("完全削除をキャンセルしました。");
            return Ok(());
        }
    }

    let op_group_id = format!("trash-delete-{}", Utc::now().timestamp_millis());
    let mut report = TrashActionReport {
        action: if clean {
            if expired_only {
                "clean-expired".into()
            } else {
                "clean".into()
            }
        } else {
            "delete".into()
        },
        dry_run,
        matched: targets.len(),
        succeeded: 0,
        would_apply: 0,
        last_copy_count,
        skipped: 0,
        errors: 0,
        total_bytes: 0,
        deleted_orphan_assets: 0,
        deleted_orphan_contents: 0,
        items: Vec::new(),
    };

    let pb = if dry_run || quiet || targets.is_empty() {
        ProgressBar::hidden()
    } else {
        let bar = ProgressBar::with_draw_target(
            Some(targets.len() as u64),
            ProgressDrawTarget::stderr(),
        );
        bar.set_style(
            ProgressStyle::with_template(
                "{spinner:.cyan} {msg} [{pos}/{len}] ({elapsed_precise})",
            )
            .unwrap_or_else(|_| ProgressStyle::default_bar()),
        );
        bar.set_message("ゴミ箱ファイルを完全削除中...");
        bar.enable_steady_tick(std::time::Duration::from_millis(120));
        bar
    };

    for rec in targets {
        pb.inc(1);
        let sz = rec.byte_size.max(0) as u64;
        if dry_run {
            report.would_apply += 1;
            report.total_bytes += sz;
            report.items.push(TrashActionItemResult {
                trash_record_id: Some(rec.id),
                quarantine_record_id: None,
                file_id: rec.file_id,
                asset_id: rec.asset_id,
                storage_id: rec.orig_storage_id,
                rel_path: rec.orig_rel_path,
                byte_size: sz,
                is_last_copy: rec.is_last_copy,
                status: "would_delete".into(),
                detail: Some(rec.trash_path),
            });
            continue;
        }

        let trash_path = PathBuf::from(&rec.trash_path);
        // Symlink guard before deleting
        if let Ok(meta) = std::fs::symlink_metadata(&trash_path) {
            if meta.file_type().is_symlink() {
                report.errors += 1;
                report.items.push(TrashActionItemResult {
                    trash_record_id: Some(rec.id),
                    quarantine_record_id: None,
                    file_id: rec.file_id,
                    asset_id: rec.asset_id,
                    storage_id: rec.orig_storage_id,
                    rel_path: rec.orig_rel_path,
                    byte_size: sz,
                    is_last_copy: rec.is_last_copy,
                    status: "error".into(),
                    detail: Some(format!(
                        "refusing to delete symlink at {} (Fail Closed)",
                        trash_path.display()
                    )),
                });
                continue;
            }
        }

        let jid = db.insert_journal_entry(&JournalEntryInput {
            op_group_id: op_group_id.clone(),
            op_type: "trash_delete".to_string(),
            state: "planned".to_string(),
            host_id: Some(cfg.host.id.clone()),
            asset_id: rec.asset_id,
            file_id: rec.file_id,
            src_storage_id: Some(rec.orig_storage_id.clone()),
            src_rel_path: Some(rec.trash_path.clone()),
            dst_storage_id: None,
            dst_rel_path: None,
            expected_algo: Some(rec.hash_algo.clone()),
            expected_hash: (!rec.hash_hex.is_empty()).then_some(rec.hash_hex.clone()),
            actual_hash: None,
            byte_size: Some(rec.byte_size),
            error_message: rec.is_last_copy.then(|| "last_copy_deleted".to_string()),
        })?;

        let remove_res = if trash_path.exists() {
            std::fs::remove_file(&trash_path)
        } else {
            Ok(())
        };

        match remove_res {
            Ok(()) => {
                let (oa, oc) = db.commit_trash_permanent_delete(rec.id, Some(jid))?;
                report.succeeded += 1;
                report.total_bytes += sz;
                report.deleted_orphan_assets += oa;
                report.deleted_orphan_contents += oc;
                report.items.push(TrashActionItemResult {
                    trash_record_id: Some(rec.id),
                    quarantine_record_id: None,
                    file_id: rec.file_id,
                    asset_id: rec.asset_id,
                    storage_id: rec.orig_storage_id,
                    rel_path: rec.orig_rel_path,
                    byte_size: sz,
                    is_last_copy: rec.is_last_copy,
                    status: "deleted".into(),
                    detail: None,
                });
            }
            Err(err) => {
                let msg = format!("failed to remove {}: {err}", trash_path.display());
                let _ = db.update_journal_state(jid, "failed", None, Some(&msg));
                report.errors += 1;
                report.items.push(TrashActionItemResult {
                    trash_record_id: Some(rec.id),
                    quarantine_record_id: None,
                    file_id: rec.file_id,
                    asset_id: rec.asset_id,
                    storage_id: rec.orig_storage_id,
                    rel_path: rec.orig_rel_path,
                    byte_size: sz,
                    is_last_copy: rec.is_last_copy,
                    status: "error".into(),
                    detail: Some(msg),
                });
            }
        }
    }
    pb.finish_and_clear();

    if report.succeeded > 0 {
        refresh_summaries_with_spinner(&db, quiet);
    }

    print_trash_action_report(&report, format)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn cmd_quarantine_to_trash(
    config_path: &Path,
    spec: Option<&str>,
    all: bool,
    allow_last_copy: bool,
    dry_run: bool,
    yes: bool,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    if spec.is_none() && !all {
        anyhow::bail!(
            "specify quarantine record ID(s) (`--trash <SPEC>`, e.g. `1-5,10`) or `--trash-all`"
        );
    }
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let mut db = if dry_run {
        Database::open_read_only(&cfg.general.db_path)?
    } else {
        let db = Database::open(&cfg.general.db_path)?;
        db.upsert_host(&cfg.host.id, &cfg.host.name, current_host_os())?;
        db
    };

    let targets = if all {
        db.list_quarantine_records(true, None)?
    } else {
        let ids = parse_id_spec(spec.unwrap())?;
        let mut selected = Vec::with_capacity(ids.len());
        for qid in ids {
            match db.get_quarantine_record(qid)? {
                Some(r) if r.status == "quarantined" => selected.push(r),
                Some(r) => anyhow::bail!("quarantine record #{qid} is already '{}'", r.status),
                None => anyhow::bail!("quarantine record #{qid} not found"),
            }
        }
        selected
    };

    let mut target_items = Vec::with_capacity(targets.len());
    let mut last_copy_count = 0usize;
    for rec in targets {
        let present_copies = db.count_present_copies_for_content(rec.content_id, None)?;
        // A file quarantined by `conflict --resolve use-backup` has its own (corrupt/shrunk)
        // content_id with 0 other copies, but is NOT a last-copy photo if the healthy replacement
        // is confirmed present at the original path.
        let replaced_at_orig_path = rec.reason.starts_with("resolve-conflict: replaced from ")
            && db
                .get_file_conflict_detail(&rec.orig_storage_id, &rec.orig_rel_path)?
                .map(|d| d.presence == "present")
                .unwrap_or(false);
        let is_last_copy = present_copies == 0 && !replaced_at_orig_path;
        if is_last_copy {
            last_copy_count += 1;
        }
        target_items.push((rec, is_last_copy));
    }

    let total_bytes: u64 = target_items
        .iter()
        .map(|(r, _)| r.byte_size.max(0) as u64)
        .sum();

    if !dry_run {
        if last_copy_count > 0 && !allow_last_copy {
            anyhow::bail!(
                "refusing to move {last_copy_count} LAST-COPY quarantined file(s) to trash without `--allow-last-copy` (preview with `-n` first)"
            );
        }
        if !yes && !target_items.is_empty() && matches!(format, OutputFormat::Text) {
            let prompt = if last_copy_count > 0 {
                format!(
                    "警告: 他に健全コピーがない {last_copy_count} 件を含む隔離ファイル {} 件（{}）をゴミ箱へ移動しますか？",
                    target_items.len(),
                    human_bytes(total_bytes)
                )
            } else {
                format!(
                    "隔離中のファイル {} 件（{}）をゴミ箱（.wing-photovault-trash）へ移動しますか？",
                    target_items.len(),
                    human_bytes(total_bytes)
                )
            };
            if !ux::confirm_yes_no(&prompt)? {
                println!("ゴミ箱への移動をキャンセルしました。");
                return Ok(());
            }
        }
    }

    let storage_map: HashMap<&str, &StorageConfig> =
        cfg.storages.iter().map(|s| (s.id.as_str(), s)).collect();
    let op_stamp = Utc::now().format("%Y%m%dT%H%M%S_%3f").to_string();
    let op_group_id = format!("quarantine-to-trash-{}", Utc::now().timestamp_millis());
    let expires_at = compute_trash_expires_at(cfg.trash.retention_days);

    let mut report = TrashActionReport {
        action: "quarantine-to-trash".into(),
        dry_run,
        matched: target_items.len(),
        succeeded: 0,
        would_apply: 0,
        last_copy_count,
        skipped: 0,
        errors: 0,
        total_bytes: 0,
        deleted_orphan_assets: 0,
        deleted_orphan_contents: 0,
        items: Vec::new(),
    };

    for (rec, is_last_copy) in target_items {
        let sz = rec.byte_size.max(0) as u64;
        let Some(&st) = storage_map.get(rec.orig_storage_id.as_str()) else {
            report.errors += 1;
            report.items.push(TrashActionItemResult {
                trash_record_id: None,
                quarantine_record_id: Some(rec.id),
                file_id: Some(rec.file_id),
                asset_id: rec.asset_id,
                storage_id: rec.orig_storage_id,
                rel_path: rec.orig_rel_path,
                byte_size: sz,
                is_last_copy,
                status: "error".into(),
                detail: Some("original storage not configured".into()),
            });
            continue;
        };
        if let Err(err) = verify_storage_writable_and_identity(&db, st, "original") {
            report.errors += 1;
            report.items.push(TrashActionItemResult {
                trash_record_id: None,
                quarantine_record_id: Some(rec.id),
                file_id: Some(rec.file_id),
                asset_id: rec.asset_id,
                storage_id: rec.orig_storage_id,
                rel_path: rec.orig_rel_path,
                byte_size: sz,
                is_last_copy,
                status: "error".into(),
                detail: Some(err.to_string()),
            });
            continue;
        }
        let q_path = PathBuf::from(&rec.quarantine_path);
        if !q_path.is_file() {
            report.errors += 1;
            report.items.push(TrashActionItemResult {
                trash_record_id: None,
                quarantine_record_id: Some(rec.id),
                file_id: Some(rec.file_id),
                asset_id: rec.asset_id,
                storage_id: rec.orig_storage_id,
                rel_path: rec.orig_rel_path,
                byte_size: sz,
                is_last_copy,
                status: "error".into(),
                detail: Some(format!("quarantined file missing on disk: {}", q_path.display())),
            });
            continue;
        }
        let trash_box_root = st.root.join(TRASH_DIR_NAME);
        let trash_rel = format!("{op_stamp}/{}", rec.orig_rel_path);
        let trash_abs = match safe_join_rel_path(&trash_box_root, &trash_rel, false) {
            Ok(p) => p,
            Err(err) => {
                report.errors += 1;
                report.items.push(TrashActionItemResult {
                    trash_record_id: None,
                    quarantine_record_id: Some(rec.id),
                    file_id: Some(rec.file_id),
                    asset_id: rec.asset_id,
                    storage_id: rec.orig_storage_id,
                    rel_path: rec.orig_rel_path,
                    byte_size: sz,
                    is_last_copy,
                    status: "error".into(),
                    detail: Some(err),
                });
                continue;
            }
        };
        let trash_abs_str = trash_abs.to_string_lossy().into_owned();
        let algo = parse_hash_algo_str(&rec.hash_algo);

        if dry_run {
            let blocked_last_copy = is_last_copy && !allow_last_copy;
            if blocked_last_copy {
                report.skipped += 1;
            } else {
                report.would_apply += 1;
                report.total_bytes += sz;
            }
            report.items.push(TrashActionItemResult {
                trash_record_id: None,
                quarantine_record_id: Some(rec.id),
                file_id: Some(rec.file_id),
                asset_id: rec.asset_id,
                storage_id: rec.orig_storage_id,
                rel_path: rec.orig_rel_path,
                byte_size: sz,
                is_last_copy,
                status: if blocked_last_copy {
                    "blocked_last_copy".into()
                } else {
                    "would_trash".into()
                },
                detail: if blocked_last_copy {
                    Some(
                        "LAST REMAINING COPY in catalog — would be REFUSED without --allow-last-copy"
                            .into(),
                    )
                } else {
                    Some(trash_abs_str)
                },
            });
            continue;
        }

        let jid = db.insert_journal_entry(&JournalEntryInput {
            op_group_id: op_group_id.clone(),
            op_type: "quarantine_to_trash".to_string(),
            state: "planned".to_string(),
            host_id: Some(cfg.host.id.clone()),
            asset_id: rec.asset_id,
            file_id: Some(rec.file_id),
            src_storage_id: None,
            src_rel_path: Some(rec.quarantine_path.clone()),
            dst_storage_id: Some(rec.orig_storage_id.clone()),
            dst_rel_path: Some(trash_abs_str.clone()),
            expected_algo: Some(rec.hash_algo.clone()),
            expected_hash: (!rec.hash_hex.is_empty()).then_some(rec.hash_hex.clone()),
            actual_hash: None,
            byte_size: Some(rec.byte_size),
            error_message: is_last_copy.then(|| "last_copy_confirmed".to_string()),
        })?;

        match move_file_to_hidden_box(&q_path, &trash_abs, algo, &rec.hash_hex, false) {
            Ok(()) => {
                let tid = db.commit_quarantine_to_trash(
                    rec.id,
                    &TrashRecordInput {
                        file_id: rec.file_id,
                        asset_id: rec.asset_id,
                        content_id: rec.content_id,
                        orig_storage_id: rec.orig_storage_id.clone(),
                        orig_rel_path: rec.orig_rel_path.clone(),
                        orig_role: rec.orig_role.clone(),
                        trash_path: trash_abs_str,
                        hash_algo: rec.hash_algo.clone(),
                        hash_hex: rec.hash_hex.clone(),
                        byte_size: rec.byte_size,
                        reason: format!("quarantine:{}", rec.reason),
                        is_last_copy,
                        expires_at: expires_at.clone(),
                    },
                    Some(jid),
                )?;
                report.succeeded += 1;
                report.total_bytes += sz;
                report.items.push(TrashActionItemResult {
                    trash_record_id: Some(tid),
                    quarantine_record_id: Some(rec.id),
                    file_id: Some(rec.file_id),
                    asset_id: rec.asset_id,
                    storage_id: rec.orig_storage_id,
                    rel_path: rec.orig_rel_path,
                    byte_size: sz,
                    is_last_copy,
                    status: "trashed".into(),
                    detail: None,
                });
            }
            Err(err) => {
                let msg = format!("{err}");
                let _ = db.update_journal_state(jid, "failed", None, Some(&msg));
                report.errors += 1;
                report.items.push(TrashActionItemResult {
                    trash_record_id: None,
                    quarantine_record_id: Some(rec.id),
                    file_id: Some(rec.file_id),
                    asset_id: rec.asset_id,
                    storage_id: rec.orig_storage_id,
                    rel_path: rec.orig_rel_path,
                    byte_size: sz,
                    is_last_copy,
                    status: "error".into(),
                    detail: Some(msg),
                });
            }
        }
    }

    if report.succeeded > 0 {
        refresh_summaries_with_spinner(&db, quiet);
    }

    print_trash_action_report(&report, format)
}

#[allow(clippy::too_many_arguments)]
fn cmd_trash_to_quarantine(
    config_path: &Path,
    spec: Option<&str>,
    all: bool,
    dry_run: bool,
    yes: bool,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    if spec.is_none() && !all {
        anyhow::bail!(
            "specify trash record ID(s) (`--quarantine <SPEC>`, e.g. `1-5,10`) or `--quarantine-all`"
        );
    }
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let mut db = if dry_run {
        Database::open_read_only(&cfg.general.db_path)?
    } else {
        let db = Database::open(&cfg.general.db_path)?;
        db.upsert_host(&cfg.host.id, &cfg.host.name, current_host_os())?;
        db
    };

    let now = Utc::now().to_rfc3339();
    let targets = if all {
        db.list_trash_records(true, false, &now, None)?
    } else {
        let ids = parse_id_spec(spec.unwrap())?;
        let mut selected = Vec::with_capacity(ids.len());
        for tid in ids {
            match db.get_trash_record(tid)? {
                Some(r) if r.status == "trashed" => selected.push(r),
                Some(r) => anyhow::bail!("trash record #{tid} is already '{}'", r.status),
                None => anyhow::bail!("trash record #{tid} not found"),
            }
        }
        selected
    };

    if !dry_run && !yes && !targets.is_empty() && matches!(format, OutputFormat::Text) {
        let total_bytes: u64 = targets.iter().map(|r| r.byte_size.max(0) as u64).sum();
        if !ux::confirm_yes_no(&format!(
            "ゴミ箱のファイル {} 件（{}）を隔離（quarantine）へ戻しますか？",
            targets.len(),
            human_bytes(total_bytes)
        ))? {
            println!("隔離への移動をキャンセルしました。");
            return Ok(());
        }
    }

    let explicit_q_storage: Option<&StorageConfig> = cfg
        .storages
        .iter()
        .find(|s| s.tier == StorageTier::Quarantine && s.allows_mutation());
    let storage_map: HashMap<&str, &StorageConfig> =
        cfg.storages.iter().map(|s| (s.id.as_str(), s)).collect();
    let op_stamp = Utc::now().format("%Y%m%dT%H%M%S_%3f").to_string();
    let op_group_id = format!("trash-to-quarantine-{}", Utc::now().timestamp_millis());

    let mut report = TrashActionReport {
        action: "trash-to-quarantine".into(),
        dry_run,
        matched: targets.len(),
        succeeded: 0,
        would_apply: 0,
        last_copy_count: targets.iter().filter(|r| r.is_last_copy).count(),
        skipped: 0,
        errors: 0,
        total_bytes: 0,
        deleted_orphan_assets: 0,
        deleted_orphan_contents: 0,
        items: Vec::new(),
    };

    let explicit_q_check: Option<std::result::Result<(), String>> = explicit_q_storage.map(|q_st| {
        verify_storage_writable_and_identity(&db, q_st, "quarantine destination")
            .map_err(|e| e.to_string())
    });

    let mut reserved_paths: HashSet<PathBuf> = HashSet::new();

    for rec in targets {
        let sz = rec.byte_size.max(0) as u64;
        if rec.file_id.is_none() || rec.content_id.is_none() {
            report.errors += 1;
            report.items.push(TrashActionItemResult {
                trash_record_id: Some(rec.id),
                quarantine_record_id: None,
                file_id: rec.file_id,
                asset_id: rec.asset_id,
                storage_id: rec.orig_storage_id,
                rel_path: rec.orig_rel_path,
                byte_size: sz,
                is_last_copy: rec.is_last_copy,
                status: "error".into(),
                detail: Some("trash record missing file_id or content_id (Fail Closed)".into()),
            });
            continue;
        }
        let Some(&st) = storage_map.get(rec.orig_storage_id.as_str()) else {
            report.errors += 1;
            report.items.push(TrashActionItemResult {
                trash_record_id: Some(rec.id),
                quarantine_record_id: None,
                file_id: rec.file_id,
                asset_id: rec.asset_id,
                storage_id: rec.orig_storage_id,
                rel_path: rec.orig_rel_path,
                byte_size: sz,
                is_last_copy: rec.is_last_copy,
                status: "error".into(),
                detail: Some("original storage not configured".into()),
            });
            continue;
        };
        if let Err(err) = verify_storage_writable_and_identity(&db, st, "original") {
            report.errors += 1;
            report.items.push(TrashActionItemResult {
                trash_record_id: Some(rec.id),
                quarantine_record_id: None,
                file_id: rec.file_id,
                asset_id: rec.asset_id,
                storage_id: rec.orig_storage_id,
                rel_path: rec.orig_rel_path,
                byte_size: sz,
                is_last_copy: rec.is_last_copy,
                status: "error".into(),
                detail: Some(err.to_string()),
            });
            continue;
        }
        if let Some(Err(q_err)) = explicit_q_check.as_ref() {
            report.errors += 1;
            report.items.push(TrashActionItemResult {
                trash_record_id: Some(rec.id),
                quarantine_record_id: None,
                file_id: rec.file_id,
                asset_id: rec.asset_id,
                storage_id: rec.orig_storage_id,
                rel_path: rec.orig_rel_path,
                byte_size: sz,
                is_last_copy: rec.is_last_copy,
                status: "error".into(),
                detail: Some(q_err.clone()),
            });
            continue;
        }
        let src_trash = PathBuf::from(&rec.trash_path);
        if !src_trash.is_file() {
            report.errors += 1;
            report.items.push(TrashActionItemResult {
                trash_record_id: Some(rec.id),
                quarantine_record_id: None,
                file_id: rec.file_id,
                asset_id: rec.asset_id,
                storage_id: rec.orig_storage_id,
                rel_path: rec.orig_rel_path,
                byte_size: sz,
                is_last_copy: rec.is_last_copy,
                status: "error".into(),
                detail: Some(format!("trashed file missing on disk: {}", src_trash.display())),
            });
            continue;
        }

        let (q_root, base_q_rel) = match explicit_q_storage {
            Some(q_st) => (q_st.root.clone(), format!("{}/{}", rec.orig_storage_id, rec.orig_rel_path)),
            None => (st.root.join(QUARANTINE_DIR_NAME), rec.orig_rel_path.clone()),
        };
        let mut q_abs = match safe_join_rel_path(&q_root, &base_q_rel, false) {
            Ok(p) => p,
            Err(err) => {
                report.errors += 1;
                report.items.push(TrashActionItemResult {
                    trash_record_id: Some(rec.id),
                    quarantine_record_id: None,
                    file_id: rec.file_id,
                    asset_id: rec.asset_id,
                    storage_id: rec.orig_storage_id,
                    rel_path: rec.orig_rel_path,
                    byte_size: sz,
                    is_last_copy: rec.is_last_copy,
                    status: "error".into(),
                    detail: Some(err),
                });
                continue;
            }
        };
        if q_abs.exists() || reserved_paths.contains(&q_abs) {
            let stamped_rel = format!("{op_stamp}/{base_q_rel}");
            match safe_join_rel_path(&q_root, &stamped_rel, false) {
                Ok(p) => q_abs = p,
                Err(err) => {
                    report.errors += 1;
                    report.items.push(TrashActionItemResult {
                        trash_record_id: Some(rec.id),
                        quarantine_record_id: None,
                        file_id: rec.file_id,
                        asset_id: rec.asset_id,
                        storage_id: rec.orig_storage_id,
                        rel_path: rec.orig_rel_path,
                        byte_size: sz,
                        is_last_copy: rec.is_last_copy,
                        status: "error".into(),
                        detail: Some(err),
                    });
                    continue;
                }
            }
        }
        reserved_paths.insert(q_abs.clone());
        let q_abs_str = q_abs.to_string_lossy().into_owned();
        let algo = parse_hash_algo_str(&rec.hash_algo);

        if dry_run {
            match move_file_to_hidden_box(&src_trash, &q_abs, algo, &rec.hash_hex, true) {
                Ok(()) => {
                    report.would_apply += 1;
                    report.total_bytes += sz;
                    report.items.push(TrashActionItemResult {
                        trash_record_id: Some(rec.id),
                        quarantine_record_id: None,
                        file_id: rec.file_id,
                        asset_id: rec.asset_id,
                        storage_id: rec.orig_storage_id,
                        rel_path: rec.orig_rel_path,
                        byte_size: sz,
                        is_last_copy: rec.is_last_copy,
                        status: "would_quarantine".into(),
                        detail: Some(q_abs_str),
                    });
                }
                Err(err) => {
                    report.errors += 1;
                    report.items.push(TrashActionItemResult {
                        trash_record_id: Some(rec.id),
                        quarantine_record_id: None,
                        file_id: rec.file_id,
                        asset_id: rec.asset_id,
                        storage_id: rec.orig_storage_id,
                        rel_path: rec.orig_rel_path,
                        byte_size: sz,
                        is_last_copy: rec.is_last_copy,
                        status: "error".into(),
                        detail: Some(err.to_string()),
                    });
                }
            }
            continue;
        }

        let jid = db.insert_journal_entry(&JournalEntryInput {
            op_group_id: op_group_id.clone(),
            op_type: "trash_to_quarantine".to_string(),
            state: "planned".to_string(),
            host_id: Some(cfg.host.id.clone()),
            asset_id: rec.asset_id,
            file_id: rec.file_id,
            src_storage_id: Some(rec.orig_storage_id.clone()),
            src_rel_path: Some(rec.trash_path.clone()),
            dst_storage_id: None,
            dst_rel_path: Some(q_abs_str.clone()),
            expected_algo: Some(rec.hash_algo.clone()),
            expected_hash: (!rec.hash_hex.is_empty()).then_some(rec.hash_hex.clone()),
            actual_hash: None,
            byte_size: Some(rec.byte_size),
            error_message: None,
        })?;

        match move_file_to_hidden_box(&src_trash, &q_abs, algo, &rec.hash_hex, false) {
            Ok(()) => {
                let qid = db.commit_trash_to_quarantine(rec.id, &q_abs_str, Some(jid))?;
                report.succeeded += 1;
                report.total_bytes += sz;
                report.items.push(TrashActionItemResult {
                    trash_record_id: Some(rec.id),
                    quarantine_record_id: Some(qid),
                    file_id: rec.file_id,
                    asset_id: rec.asset_id,
                    storage_id: rec.orig_storage_id,
                    rel_path: rec.orig_rel_path,
                    byte_size: sz,
                    is_last_copy: rec.is_last_copy,
                    status: "quarantined".into(),
                    detail: Some(q_abs_str),
                });
            }
            Err(err) => {
                let msg = format!("{err}");
                let _ = db.update_journal_state(jid, "failed", None, Some(&msg));
                report.errors += 1;
                report.items.push(TrashActionItemResult {
                    trash_record_id: Some(rec.id),
                    quarantine_record_id: None,
                    file_id: rec.file_id,
                    asset_id: rec.asset_id,
                    storage_id: rec.orig_storage_id,
                    rel_path: rec.orig_rel_path,
                    byte_size: sz,
                    is_last_copy: rec.is_last_copy,
                    status: "error".into(),
                    detail: Some(msg),
                });
            }
        }
    }

    if report.succeeded > 0 {
        refresh_summaries_with_spinner(&db, quiet);
    }

    print_trash_action_report(&report, format)
}
