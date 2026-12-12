use crate::cli::*;
use crate::common::*;
use crate::ui;
use crate::ux;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use anyhow::{Context, Result};
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use rayon::prelude::*;
use serde::Serialize;
use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::copy::{
    safe_join_rel_path, verified_copy_file, CopyStatus,
    VerifiedCopyResult,
};
use wing_photovault_core::model::{
    current_host_os, HashAlgorithm, StorageStatus, StorageTier,
};
use wing_photovault_core::platform::available_disk_bytes;
use wing_photovault_core::volume::{verify_volume_identity, VolumeCheck};
use wing_photovault_db::{
    Database, JournalEntryInput,
};

#[derive(Debug, Clone, Serialize)]
pub(crate) struct CascadeMoveStep {
    pub(crate) stage: String,
    pub(crate) from_storage_id: String,
    pub(crate) to_storage_id: String,
    pub(crate) folder: String,
    pub(crate) files: u64,
    pub(crate) bytes: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) file_ids: Vec<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct CascadeArchiveEviction {
    pub(crate) storage_id: String,
    pub(crate) folder: String,
    pub(crate) files: u64,
    pub(crate) bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct CascadeSpaceDelta {
    pub(crate) storage_id: String,
    pub(crate) tier: String,
    pub(crate) usable_free_before: u64,
    pub(crate) usable_free_after: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct CascadeSourceFilter {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) path_prefix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) year: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) from_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) to_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) older_than_days: Option<u64>,
}

impl CascadeSourceFilter {
    pub(crate) fn is_empty(&self) -> bool {
        self.path_prefix.is_none()
            && self.year.is_none()
            && self.from_date.is_none()
            && self.to_date.is_none()
            && self.older_than_days.is_none()
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct CascadeMovePlan {
    pub(crate) src_storage_id: String,
    pub(crate) target_free_bytes: u64,
    pub(crate) planned_free_bytes: u64,
    pub(crate) source_filter: CascadeSourceFilter,
    /// Policy used for downstream push-down (`WARM -> ARCHIVE`) and `ARCHIVE` eviction.
    pub(crate) downstream_policy: String,
    pub(crate) archive_evictions: Vec<CascadeArchiveEviction>,
    /// Execution order: downstream (`WARM -> ARCHIVE`) first, then upstream (`HOT -> WARM` / `HOT -> ARCHIVE`).
    pub(crate) steps: Vec<CascadeMoveStep>,
    /// Non-zero when `ARCHIVE` cannot fit the cascade even after evicting all backed-up oldest archive folders.
    pub(crate) archive_shortfall_bytes: u64,
    pub(crate) space_simulation: Vec<CascadeSpaceDelta>,
}

/// Pure, deterministic cascade planner (`HOT -> WARM -> ARCHIVE`) with `ARCHIVE` overflow detection.
/// Takes `usable_free_map` explicitly so unit tests can simulate tight/full drives deterministically.
#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_cascade_move(
    cfg: &Config,
    db: &Database,
    src_storage: &StorageConfig,
    target_free_bytes: u64,
    usable_free_map: &std::collections::HashMap<String, u64>,
    allow_unbacked: bool,
    include_pinned: bool,
    source_filter: &CascadeSourceFilter,
) -> Result<CascadeMovePlan> {
    if !matches!(src_storage.tier, StorageTier::Hot | StorageTier::Warm) {
        anyhow::bail!(
            "--cascade requires a Hot or Warm source storage (got '{}' with tier={})",
            src_storage.id,
            src_storage.tier
        );
    }

    let mut sim_free = usable_free_map.clone();
    const DOWNSTREAM_POLICY: &str =
        "oldest eligible folders across downstream tier (upstream date/path filters apply only to source)";

    let pick_eligible_folders = |st: &StorageConfig,
                                 require_backed_up: bool,
                                 filter: Option<&CascadeSourceFilter>|
     -> Result<Vec<(wing_photovault_db::MoveFolderSummary, Vec<i64>)>> {
        let cands = match filter {
            Some(f) => db.select_move_candidates_range(
                &st.id,
                f.path_prefix.as_deref(),
                f.year.as_deref(),
                f.from_date.as_deref(),
                f.to_date.as_deref(),
            )?,
            None => db.select_move_candidates_range(&st.id, None, None, None, None)?,
        };
        let protect_pinned = st.tier == StorageTier::Hot && !include_pinned;
        let filtered: Vec<wing_photovault_db::MoveCandidateRow> = cands
            .into_iter()
            .filter(|c| {
                if protect_pinned && c.is_hot_pinned {
                    return false;
                }
                if require_backed_up && !c.is_backed_up {
                    return false;
                }
                true
            })
            .collect();
        let mut by_folder_ids: std::collections::HashMap<String, Vec<i64>> =
            std::collections::HashMap::new();
        for c in &filtered {
            by_folder_ids
                .entry(c.folder.clone())
                .or_default()
                .push(c.file_id);
        }
        let mut summaries = wing_photovault_db::summarize_move_folders(&filtered);
        if let Some(days) = filter.and_then(|f| f.older_than_days) {
            let cutoff = (chrono::Utc::now() - chrono::Duration::days(days as i64))
                .format("%Y-%m-%d")
                .to_string();
            summaries.retain(|f| {
                f.newest_captured_at
                    .as_deref()
                    .map(|ts| &ts[..10.min(ts.len())] <= cutoff.as_str())
                    .unwrap_or(false)
            });
        }
        Ok(summaries
            .into_iter()
            .map(|s| {
                let ids = by_folder_ids.remove(&s.folder).unwrap_or_default();
                (s, ids)
            })
            .collect())
    };

    // 1. Select oldest eligible folders on `src_storage` (applying `source_filter`) until `acc >= target_free_bytes`.
    let src_folders = pick_eligible_folders(src_storage, !allow_unbacked, Some(source_filter))?;
    let mut picked_src = Vec::new();
    let mut planned_free_bytes = 0u64;
    for (f, ids) in src_folders {
        if planned_free_bytes >= target_free_bytes {
            break;
        }
        planned_free_bytes = planned_free_bytes.saturating_add(f.bytes);
        picked_src.push((f, ids));
    }

    if picked_src.is_empty() {
        return Ok(CascadeMovePlan {
            src_storage_id: src_storage.id.clone(),
            target_free_bytes,
            planned_free_bytes: 0,
            source_filter: source_filter.clone(),
            downstream_policy: DOWNSTREAM_POLICY.to_string(),
            archive_evictions: Vec::new(),
            steps: Vec::new(),
            archive_shortfall_bytes: 0,
            space_simulation: Vec::new(),
        });
    }

    let sorted_tier_storages = |tier: StorageTier, exclude: Option<&str>| -> Vec<&StorageConfig> {
        let mut v: Vec<&StorageConfig> = cfg
            .storages
            .iter()
            .filter(|s| {
                s.tier == tier
                    && s.allows_mutation()
                    && !s.sealed
                    && exclude != Some(s.id.as_str())
                    && sim_free.contains_key(&s.id)
            })
            .collect();
        v.sort_by(|a, b| {
            b.effective_priority()
                .cmp(&a.effective_priority())
                .then_with(|| {
                    sim_free
                        .get(&b.id)
                        .copied()
                        .unwrap_or(0)
                        .cmp(&sim_free.get(&a.id).copied().unwrap_or(0))
                })
                .then_with(|| a.id.cmp(&b.id))
        });
        v
    };

    let warm_storages = if src_storage.tier == StorageTier::Hot {
        sorted_tier_storages(StorageTier::Warm, Some(&src_storage.id))
    } else {
        Vec::new()
    };
    let archive_storages = sorted_tier_storages(StorageTier::Archive, Some(&src_storage.id));

    let next_tier = if src_storage.tier == StorageTier::Hot && !warm_storages.is_empty() {
        StorageTier::Warm
    } else {
        StorageTier::Archive
    };

    let mut downstream_steps: Vec<CascadeMoveStep> = Vec::new();
    let mut upstream_steps: Vec<CascadeMoveStep> = Vec::new();
    let mut archive_evictions: Vec<CascadeArchiveEviction> = Vec::new();
    let mut archive_shortfall_bytes = 0u64;

    // 2. If `HOT -> WARM` overflows total `WARM` usable free space, plan `WARM -> ARCHIVE` push-down first.
    let mut need_archive_bytes = 0u64;
    let mut warm_push_folders: Vec<(&StorageConfig, wing_photovault_db::MoveFolderSummary, Vec<i64>)> =
        Vec::new();

    if next_tier == StorageTier::Warm {
        let warm_avail: u64 = warm_storages
            .iter()
            .map(|s| sim_free.get(&s.id).copied().unwrap_or(0))
            .sum();
        if warm_avail < planned_free_bytes {
            let mut shortfall = planned_free_bytes - warm_avail;
            // Gather oldest eligible folders across all Warm storages (oldest captured_at first)
            let mut warm_pool: Vec<(&StorageConfig, wing_photovault_db::MoveFolderSummary, Vec<i64>)> =
                Vec::new();
            for ws in &warm_storages {
                for (f, ids) in pick_eligible_folders(ws, !allow_unbacked, None)? {
                    warm_pool.push((*ws, f, ids));
                }
            }
            warm_pool.sort_by(|(_, a, _), (_, b, _)| {
                a.oldest_captured_at
                    .as_deref()
                    .unwrap_or("9999")
                    .cmp(b.oldest_captured_at.as_deref().unwrap_or("9999"))
                    .then_with(|| a.folder.cmp(&b.folder))
            });
            for (ws, f, ids) in warm_pool {
                if shortfall == 0 {
                    break;
                }
                need_archive_bytes = need_archive_bytes.saturating_add(f.bytes);
                shortfall = shortfall.saturating_sub(f.bytes);
                warm_push_folders.push((ws, f, ids));
            }
        }
    } else {
        // Direct `HOT -> ARCHIVE` or `WARM -> ARCHIVE`
        need_archive_bytes = planned_free_bytes;
    }

    // 3. Check `ARCHIVE` capacity; if overflowing, find strictly backed-up oldest `ARCHIVE` folders to evict.
    if need_archive_bytes > 0 {
        let archive_avail: u64 = archive_storages
            .iter()
            .map(|s| sim_free.get(&s.id).copied().unwrap_or(0))
            .sum();
        if archive_avail < need_archive_bytes {
            let mut shortfall = need_archive_bytes - archive_avail;
            // Always require `is_backed_up == true` for ARCHIVE eviction (NEVER evict unbacked data!)
            let mut arch_pool: Vec<(&StorageConfig, wing_photovault_db::MoveFolderSummary)> =
                Vec::new();
            for a_st in &archive_storages {
                for (f, _ids) in pick_eligible_folders(a_st, true, None)? {
                    arch_pool.push((*a_st, f));
                }
            }
            arch_pool.sort_by(|(_, a), (_, b)| {
                a.oldest_captured_at
                    .as_deref()
                    .unwrap_or("9999")
                    .cmp(b.oldest_captured_at.as_deref().unwrap_or("9999"))
                    .then_with(|| a.folder.cmp(&b.folder))
            });
            for (a_st, f) in arch_pool {
                if shortfall == 0 {
                    break;
                }
                if let Some(slot) = sim_free.get_mut(&a_st.id) {
                    *slot = slot.saturating_add(f.bytes);
                }
                shortfall = shortfall.saturating_sub(f.bytes);
                archive_evictions.push(CascadeArchiveEviction {
                    storage_id: a_st.id.clone(),
                    folder: f.folder,
                    files: f.files,
                    bytes: f.bytes,
                });
            }
            archive_shortfall_bytes = shortfall;
        }
    }

    // Helper to assign a folder to the highest-priority destination storage with enough simulated free bytes.
    let assign_to_tier = |tier_storages: &[&StorageConfig],
                          sim_free: &mut std::collections::HashMap<String, u64>,
                          bytes: u64|
     -> Option<String> {
        let chosen = tier_storages
            .iter()
            .find(|s| sim_free.get(&s.id).copied().unwrap_or(0) >= bytes)
            .or_else(|| {
                tier_storages
                    .iter()
                    .max_by_key(|s| sim_free.get(&s.id).copied().unwrap_or(0))
            })?;
        if let Some(slot) = sim_free.get_mut(&chosen.id) {
            *slot = slot.saturating_sub(bytes);
        }
        Some(chosen.id.clone())
    };

    // 4. Assign downstream `WARM -> ARCHIVE` steps first (freeing space on `WARM`).
    for (ws, f, ids) in warm_push_folders {
        if let Some(dst_id) = assign_to_tier(&archive_storages, &mut sim_free, f.bytes) {
            if let Some(slot) = sim_free.get_mut(&ws.id) {
                *slot = slot.saturating_add(f.bytes);
            }
            downstream_steps.push(CascadeMoveStep {
                stage: "WARM->ARCHIVE".to_string(),
                from_storage_id: ws.id.clone(),
                to_storage_id: dst_id,
                folder: f.folder,
                files: f.files,
                bytes: f.bytes,
                file_ids: ids,
            });
        }
    }

    // 5. Assign upstream `src -> next_tier` steps.
    let next_targets = if next_tier == StorageTier::Warm {
        &warm_storages
    } else {
        &archive_storages
    };
    let stage_label = format!(
        "{}->{}",
        src_storage.tier.to_string().to_ascii_uppercase(),
        next_tier.to_string().to_ascii_uppercase()
    );
    for (f, ids) in picked_src {
        if let Some(dst_id) = assign_to_tier(next_targets, &mut sim_free, f.bytes) {
            if let Some(slot) = sim_free.get_mut(&src_storage.id) {
                *slot = slot.saturating_add(f.bytes);
            }
            upstream_steps.push(CascadeMoveStep {
                stage: stage_label.clone(),
                from_storage_id: src_storage.id.clone(),
                to_storage_id: dst_id,
                folder: f.folder,
                files: f.files,
                bytes: f.bytes,
                file_ids: ids,
            });
        } else if archive_shortfall_bytes == 0 {
            archive_shortfall_bytes = archive_shortfall_bytes.saturating_add(f.bytes);
        }
    }

    let mut steps = downstream_steps;
    steps.extend(upstream_steps);

    let mut involved: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    involved.insert(&src_storage.id);
    for e in &archive_evictions {
        involved.insert(&e.storage_id);
    }
    for st in &steps {
        involved.insert(&st.from_storage_id);
        involved.insert(&st.to_storage_id);
    }
    let mut space_simulation: Vec<CascadeSpaceDelta> = involved
        .into_iter()
        .filter_map(|id| {
            let st = cfg.storages.iter().find(|s| s.id == id)?;
            Some(CascadeSpaceDelta {
                storage_id: id.to_string(),
                tier: st.tier.to_string(),
                usable_free_before: usable_free_map.get(id).copied().unwrap_or(0),
                usable_free_after: sim_free.get(id).copied().unwrap_or(0),
            })
        })
        .collect();
    space_simulation.sort_by(|a, b| {
        let ra = parse_tier_keyword(&a.tier).map(tier_sort_rank).unwrap_or(9);
        let rb = parse_tier_keyword(&b.tier).map(tier_sort_rank).unwrap_or(9);
        ra.cmp(&rb).then_with(|| a.storage_id.cmp(&b.storage_id))
    });

    Ok(CascadeMovePlan {
        src_storage_id: src_storage.id.clone(),
        target_free_bytes,
        planned_free_bytes,
        source_filter: source_filter.clone(),
        downstream_policy: DOWNSTREAM_POLICY.to_string(),
        archive_evictions,
        steps,
        archive_shortfall_bytes,
        space_simulation,
    })
}

pub(crate) fn evict_backed_archive_folder(
    cfg: &Config,
    storage: &StorageConfig,
    folder: &str,
) -> Result<(usize, u64)> {
    if storage.tier != StorageTier::Archive || !storage.allows_mutation() || !storage.root.is_dir() {
        anyhow::bail!(
            "refusing archive eviction on storage '{}' (tier={}, access_mode={}); Fail Closed",
            storage.id,
            storage.tier,
            storage.access_mode
        );
    }
    let mut db = Database::open(&cfg.general.db_path)?;
    let expected_vid = storage
        .volume_id
        .clone()
        .or_else(|| db.get_storage_volume_id(&storage.id).ok().flatten());
    if !verify_volume_identity(&storage.root, expected_vid.as_deref()).is_ok() {
        anyhow::bail!(
            "archive storage '{}' failed .wing-volume-id check (Fail Closed)",
            storage.id
        );
    }
    let cands = db.select_move_candidates_range(&storage.id, Some(folder), None, None, None)?;
    if cands.is_empty() {
        return Ok((0, 0));
    }
    let arch_root_canon = std::fs::canonicalize(&storage.root).with_context(|| {
        format!(
            "failed to canonicalize archive storage root '{}' (Fail Closed)",
            storage.root.display()
        )
    })?;

    // Phase 1 (Pre-verification): verify EVERY file in the folder BEFORE deleting anything.
    // Never rely solely on catalog `is_backed_up`; confirm live backup readability, volume identity,
    // byte size, and full content hash match, AND confirm the archive file itself was not externally modified.
    let mut backup_vid_cache: std::collections::HashMap<String, Result<(), String>> =
        std::collections::HashMap::new();
    struct VerifiedEvictTarget {
        cand: wing_photovault_db::MoveCandidateRow,
        abs: PathBuf,
        algo: HashAlgorithm,
        verified_hash: String,
        verified_size: u64,
    }
    let mut verified_targets: Vec<VerifiedEvictTarget> = Vec::with_capacity(cands.len());

    for c in cands {
        if !c.is_backed_up {
            anyhow::bail!(
                "refusing to evict unbacked archive file '{}:{}' (Fail Closed)",
                storage.id,
                c.rel_path
            );
        }
        let Some(content_id) = c.content_id else {
            anyhow::bail!(
                "refusing to evict archive file '{}:{}' without content_id (Fail Closed)",
                storage.id,
                c.rel_path
            );
        };
        let Some(expected_hash) = c.hash_hex.as_deref() else {
            anyhow::bail!(
                "refusing to evict archive file '{}:{}' without recorded content hash (Fail Closed)",
                storage.id,
                c.rel_path
            );
        };
        let algo = parse_hash_algo_str(&c.hash_algo);
        let abs = safe_join_rel_path(&storage.root, &c.rel_path, false)
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        let arch_meta = std::fs::metadata(&abs).with_context(|| {
            format!(
                "refusing to evict missing/unreadable archive file '{}:{}' (Fail Closed)",
                storage.id, c.rel_path
            )
        })?;
        if !arch_meta.is_file() {
            anyhow::bail!(
                "refusing to evict non-regular archive path '{}:{}' (Fail Closed)",
                storage.id,
                c.rel_path
            );
        }
        let arch_canon = std::fs::canonicalize(&abs).with_context(|| {
            format!(
                "failed to canonicalize archive file '{}:{}' before eviction (Fail Closed)",
                storage.id, c.rel_path
            )
        })?;
        let arch_hash = wing_photovault_core::hashing::hash_file(&abs, algo, false).with_context(
            || {
                format!(
                    "failed to hash archive file '{}:{}' before eviction (Fail Closed)",
                    storage.id, c.rel_path
                )
            },
        )?;
        if !arch_hash.hash_hex.eq_ignore_ascii_case(expected_hash) {
            anyhow::bail!(
                "refusing to evict archive file '{}:{}': archive file was externally modified (catalog {}, disk {}); Fail Closed",
                storage.id,
                c.rel_path,
                &expected_hash[..expected_hash.len().min(12)],
                &arch_hash.hash_hex[..arch_hash.hash_hex.len().min(12)]
            );
        }

        let backup_copies = db.list_backup_copies_for_content(content_id)?;
        if backup_copies.is_empty() {
            anyhow::bail!(
                "refusing to evict archive file '{}:{}': no present backup copies found in catalog (Fail Closed)",
                storage.id,
                c.rel_path
            );
        }

        let mut verified_backup = false;
        let mut failure_reasons: Vec<String> = Vec::new();
        for bk in &backup_copies {
            let Some(bk_st) = cfg
                .storages
                .iter()
                .find(|s| s.id == bk.storage_id && s.tier == StorageTier::Backup)
            else {
                failure_reasons.push(format!("{}: not configured as backup storage", bk.storage_id));
                continue;
            };
            if bk_st.id == storage.id {
                failure_reasons.push(format!("{}: same storage as archive", bk.storage_id));
                continue;
            }
            if !bk_st.root.is_dir() {
                failure_reasons.push(format!("{}: offline / root not accessible", bk.storage_id));
                continue;
            }
            match std::fs::canonicalize(&bk_st.root) {
                Ok(bk_root_canon) if bk_root_canon == arch_root_canon => {
                    failure_reasons.push(format!(
                        "{}: shares physical root with archive storage '{}'",
                        bk.storage_id, storage.id
                    ));
                    continue;
                }
                Ok(_) => {}
                Err(e) => {
                    failure_reasons.push(format!(
                        "{}: failed to canonicalize backup root ({e})",
                        bk.storage_id
                    ));
                    continue;
                }
            }
            let vid_ok = backup_vid_cache
                .entry(bk_st.id.clone())
                .or_insert_with(|| {
                    let expected_bk_vid = bk_st
                        .volume_id
                        .clone()
                        .or_else(|| db.get_storage_volume_id(&bk_st.id).ok().flatten());
                    match verify_volume_identity(&bk_st.root, expected_bk_vid.as_deref()) {
                        VolumeCheck::Matched(_) | VolumeCheck::Unconstrained { .. } => Ok(()),
                        VolumeCheck::MissingMarker { expected } => Err(format!(
                            "{}: missing .wing-volume-id marker (expected '{expected}')",
                            bk_st.id
                        )),
                        VolumeCheck::Mismatch { expected, found } => Err(format!(
                            "{}: wrong volume mounted (expected '{expected}', found '{found}')",
                            bk_st.id
                        )),
                    }
                });
            if let Err(reason) = vid_ok {
                failure_reasons.push(reason.clone());
                continue;
            }

            let bk_abs = match safe_join_rel_path(&bk_st.root, &bk.rel_path, false) {
                Ok(p) => p,
                Err(e) => {
                    failure_reasons.push(format!("{}:{}: unsafe path ({e})", bk.storage_id, bk.rel_path));
                    continue;
                }
            };
            match std::fs::canonicalize(&bk_abs) {
                Ok(bk_canon) if bk_canon == arch_canon => {
                    failure_reasons.push(format!(
                        "{}:{}: resolves to the same physical file as archive source (self-copy cannot count as backup)",
                        bk.storage_id, bk.rel_path
                    ));
                    continue;
                }
                Ok(_) => {}
                Err(e) => {
                    failure_reasons.push(format!(
                        "{}:{}: missing or cannot canonicalize ({e})",
                        bk.storage_id, bk.rel_path
                    ));
                    continue;
                }
            }
            let bk_meta = match std::fs::metadata(&bk_abs) {
                Ok(m) if m.is_file() => m,
                Ok(_) => {
                    failure_reasons.push(format!("{}:{}: not a regular file", bk.storage_id, bk.rel_path));
                    continue;
                }
                Err(e) => {
                    failure_reasons.push(format!("{}:{}: missing or unreadable ({e})", bk.storage_id, bk.rel_path));
                    continue;
                }
            };
            if bk_meta.len() != arch_meta.len() {
                failure_reasons.push(format!(
                    "{}:{}: size mismatch (archive={}, backup={})",
                    bk.storage_id,
                    bk.rel_path,
                    arch_meta.len(),
                    bk_meta.len()
                ));
                continue;
            }
            match wing_photovault_core::hashing::hash_file(&bk_abs, algo, false) {
                Ok(bk_hash) if bk_hash.hash_hex.eq_ignore_ascii_case(&arch_hash.hash_hex) => {
                    verified_backup = true;
                    break;
                }
                Ok(bk_hash) => {
                    failure_reasons.push(format!(
                        "{}:{}: hash mismatch/corrupted (expected {}, got {})",
                        bk.storage_id,
                        bk.rel_path,
                        &arch_hash.hash_hex[..arch_hash.hash_hex.len().min(12)],
                        &bk_hash.hash_hex[..bk_hash.hash_hex.len().min(12)]
                    ));
                }
                Err(e) => {
                    failure_reasons.push(format!("{}:{}: hash read failed ({e})", bk.storage_id, bk.rel_path));
                }
            }
        }

        if !verified_backup {
            anyhow::bail!(
                "refusing to evict archive file '{}:{}': no live, verified backup copy available ({}); Fail Closed",
                storage.id,
                c.rel_path,
                failure_reasons.join("; ")
            );
        }

        verified_targets.push(VerifiedEvictTarget {
            cand: c,
            abs,
            algo,
            verified_hash: arch_hash.hash_hex,
            verified_size: arch_meta.len(),
        });
    }

    // Phase 2 (Execution): all files in the folder have verified healthy backups; proceed with journaled removal.
    let op_group_id = format!("cascade-evict-{}", chrono::Utc::now().timestamp_millis());
    let mut removed = 0usize;
    let mut freed_bytes = 0u64;
    for t in verified_targets {
        let jid = db.insert_journal_entry(&JournalEntryInput {
            op_group_id: op_group_id.clone(),
            op_type: "archive_evict".to_string(),
            state: "planned".to_string(),
            host_id: Some(cfg.host.id.clone()),
            asset_id: t.cand.asset_id,
            file_id: Some(t.cand.file_id),
            src_storage_id: Some(storage.id.clone()),
            src_rel_path: Some(t.cand.rel_path.clone()),
            dst_storage_id: None,
            dst_rel_path: None,
            expected_algo: Some(t.cand.hash_algo.clone()),
            expected_hash: Some(t.verified_hash.clone()),
            actual_hash: None,
            byte_size: Some(t.verified_size as i64),
            error_message: None,
        })?;

        // Re-verify archive file immediately before removal to guard against concurrent external edits
        let recheck = wing_photovault_core::hashing::hash_file(&t.abs, t.algo, false);
        match recheck {
            Ok(h) if h.hash_hex.eq_ignore_ascii_case(&t.verified_hash) => {}
            Ok(h) => {
                let msg = format!(
                    "archive file changed between pre-check and deletion ({} -> {}); keeping file (Fail Closed)",
                    &t.verified_hash[..t.verified_hash.len().min(12)],
                    &h.hash_hex[..h.hash_hex.len().min(12)]
                );
                let _ = db.update_journal_state(jid, "failed", Some(&h.hash_hex), Some(&msg));
                anyhow::bail!("{msg}");
            }
            Err(e) => {
                let msg = format!(
                    "failed to re-verify archive file {} before deletion: {e}",
                    t.abs.display()
                );
                let _ = db.update_journal_state(jid, "failed", None, Some(&msg));
                anyhow::bail!("{msg}");
            }
        }

        std::fs::remove_file(&t.abs)
            .with_context(|| format!("failed to remove evicted archive file {}", t.abs.display()))?;
        prune_empty_parent_dirs(&t.abs, &storage.root);
        db.commit_deleted_file(t.cand.file_id, jid)?;
        removed += 1;
        freed_bytes = freed_bytes.saturating_add(t.verified_size);
    }
    Ok((removed, freed_bytes))
}

pub(crate) fn cmd_move_cascade(
    config_path: &Path,
    cfg: &Config,
    args: &MoveArgs,
    target_free_bytes: u64,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let raw_src = args.src_target.as_deref().ok_or_else(|| {
        anyhow::anyhow!("--cascade requires a source storage (e.g. `wingpv move ssd_hot_i --free 1TB -n`)")
    })?;
    let (src_storage, src_path_prefix): (&StorageConfig, Option<String>) =
        if let Some(st) = cfg.storages.iter().find(|s| s.id == raw_src) {
            (st, None)
        } else if let Some(t) = parse_tier_keyword(raw_src) {
            let st = cfg
                .storages
                .iter()
                .filter(|s| s.tier == t && s.allows_mutation() && s.root.is_dir())
                .max_by_key(|s| s.effective_priority())
                .with_context(|| format!("source tier '{raw_src}' has no online writable storage"))?;
            (st, None)
        } else {
            let (st_id, prefix) = parse_storage_target(raw_src, &cfg.storages)?;
            let st = cfg
                .storages
                .iter()
                .find(|s| s.id == st_id && s.root.is_dir())
                .with_context(|| format!("source storage '{st_id}' not found / offline"))?;
            (st, prefix)
        };

    let from_date = args
        .since
        .as_deref()
        .or(args.date.as_deref())
        .map(normalize_cli_date_from)
        .transpose()?;
    let to_date = args
        .until
        .as_deref()
        .or(args.date.as_deref())
        .map(normalize_cli_date_to)
        .transpose()?;
    validate_cli_date_range(from_date.as_deref(), to_date.as_deref())?;
    let source_filter = CascadeSourceFilter {
        path_prefix: src_path_prefix,
        year: args.year.clone(),
        from_date: from_date.clone(),
        to_date: to_date.clone(),
        older_than_days: args.older_than_days,
    };

    let mut usable_free_map = std::collections::HashMap::new();
    for s in &cfg.storages {
        if matches!(s.tier, StorageTier::Hot | StorageTier::Warm | StorageTier::Archive)
            && s.allows_mutation()
            && !s.sealed
            && s.root.is_dir()
        {
            let avail = available_disk_bytes(&s.root).unwrap_or(0);
            let reserve = s.min_free_gb.unwrap_or(0).saturating_mul(1_000_000_000);
            usable_free_map.insert(s.id.clone(), avail.saturating_sub(reserve));
        }
    }

    let plan = {
        let db = Database::open_read_only(&cfg.general.db_path)?;
        plan_cascade_move(
            cfg,
            &db,
            src_storage,
            target_free_bytes,
            &usable_free_map,
            args.allow_unbacked,
            args.include_pinned,
            &source_filter,
        )?
    };

    if matches!(format, OutputFormat::Text) {
        let prefix = if args.dry_run { "[dry-run] " } else { "" };
        println!(
            "{prefix}Cascade Move Plan: free {} on [{}] (planned={})",
            human_bytes(plan.target_free_bytes),
            plan.src_storage_id,
            human_bytes(plan.planned_free_bytes)
        );
        if !plan.source_filter.is_empty() {
            println!("  Upstream filter   : {:?}", plan.source_filter);
            println!("  Downstream policy : {}", plan.downstream_policy);
        }
        if plan.steps.is_empty() && plan.archive_evictions.is_empty() {
            println!("  No eligible folders found to move.");
            return Ok(());
        }
        if !plan.archive_evictions.is_empty() {
            let ev_bytes: u64 = plan.archive_evictions.iter().map(|e| e.bytes).sum();
            println!(
                "\n[ARCHIVE Overflow] Backed-up oldest folders eligible for local release ({} folders, {}):",
                plan.archive_evictions.len(),
                human_bytes(ev_bytes)
            );
            for e in &plan.archive_evictions {
                println!(
                    "  - [EVICT-BACKED] {}  ({} files, {}, backup verified)",
                    fmt_vault_path(&e.storage_id, &e.folder),
                    e.files,
                    human_bytes(e.bytes)
                );
            }
        }
        println!("\nMove Steps (executed downstream -> upstream):");
        for (i, st) in plan.steps.iter().enumerate() {
            println!(
                "  {}. [{}] {} -> {}  {}  ({} files, {})",
                i + 1,
                st.stage,
                st.from_storage_id,
                st.to_storage_id,
                st.folder,
                st.files,
                human_bytes(st.bytes)
            );
        }
        if !plan.space_simulation.is_empty() {
            println!("\nUsable Free Space Simulation:");
            for d in &plan.space_simulation {
                println!(
                    "  - {:<18} ({:<7}): {} -> {}",
                    d.storage_id,
                    d.tier,
                    human_bytes(d.usable_free_before),
                    human_bytes(d.usable_free_after)
                );
            }
        }
    } else if args.dry_run {
        println!("{}", serde_json::to_string_pretty(&plan)?);
    }

    if plan.archive_shortfall_bytes > 0 {
        anyhow::bail!(
            "ARCHIVE capacity shortfall of {} even after checking backed-up archive folders; add a new ARCHIVE storage or attach/run `wingpv backup` first (Fail Closed)",
            human_bytes(plan.archive_shortfall_bytes)
        );
    }

    if args.dry_run || plan.steps.is_empty() {
        return Ok(());
    }

    // Confirm execution & ARCHIVE eviction consistently across ALL output formats (Fail Closed).
    let is_tty = std::io::IsTerminal::is_terminal(&std::io::stdin());
    match evaluate_cascade_authorization(
        !plan.archive_evictions.is_empty(),
        plan.archive_evictions.len(),
        args.yes,
        args.evict_backed_archive,
        is_tty,
        format,
    )? {
        CascadeAuthDecision::Authorized => {}
        CascadeAuthDecision::NeedInteractiveConfirm { has_evictions } => {
            if has_evictions {
                let ev_bytes: u64 = plan.archive_evictions.iter().map(|e| e.bytes).sum();
                if !ux::confirm_yes_no(&format!(
                    "ARCHIVE の空き容量が不足しています。バックアップ済みの古い ARCHIVE {} フォルダ（{}）をローカルから削除して空きを作りますか？（バックアップは保持されます）",
                    plan.archive_evictions.len(),
                    human_bytes(ev_bytes)
                ))? {
                    eprintln!("キャンセルしました。変更は行っていません。");
                    return Ok(());
                }
            }
            if !ux::confirm_yes_no(&format!(
                "上記 {} ステップのカスケード移動を実行しますか？",
                plan.steps.len()
            ))? {
                eprintln!("キャンセルしました。変更は行っていません。");
                return Ok(());
            }
        }
    }

    // Step 0: Evict approved backed-up oldest archive folders first to free space on ARCHIVE.
    for ev in &plan.archive_evictions {
        let st = cfg
            .storages
            .iter()
            .find(|s| s.id == ev.storage_id)
            .with_context(|| format!("archive storage '{}' not found", ev.storage_id))?;
        let (cnt, freed) = evict_backed_archive_folder(cfg, st, &ev.folder)?;
        if matches!(format, OutputFormat::Text) {
            println!(
                "Released backed-up archive folder {} ({} files, {} freed)",
                fmt_vault_path(&ev.storage_id, &ev.folder),
                cnt,
                human_bytes(freed)
            );
        }
    }

    // Step 1..N: Execute move steps strictly downstream -> upstream, bound to the exact
    // `file_ids` snapshotted during planning so single-file or deep-subfolder path filters
    // NEVER widen to the entire event folder during execution.
    for st in &plan.steps {
        let is_upstream = st.from_storage_id == plan.src_storage_id;
        let step_file_ids: std::collections::HashSet<i64> =
            st.file_ids.iter().copied().collect();
        let effective_prefix = if is_upstream && plan.source_filter.path_prefix.is_some() {
            plan.source_filter.path_prefix.as_deref()
        } else {
            Some(st.folder.as_str())
        };
        let _ = execute_move_internal(
            config_path,
            MoveOpts {
                from_storage_id: &st.from_storage_id,
                to_storage_id: Some(&st.to_storage_id),
                list_folders: false,
                path_prefix: effective_prefix,
                year: if is_upstream {
                    plan.source_filter.year.as_deref()
                } else {
                    None
                },
                from_date: if is_upstream {
                    plan.source_filter.from_date.as_deref()
                } else {
                    None
                },
                to_date: if is_upstream {
                    plan.source_filter.to_date.as_deref()
                } else {
                    None
                },
                older_than_days: if is_upstream {
                    plan.source_filter.older_than_days
                } else {
                    None
                },
                free_gb: None,
                allow_unbacked: args.allow_unbacked,
                include_pinned: args.include_pinned,
                workers_override: args.workers,
                yes: true,
                dry_run: false,
                quiet,
            },
            Some(&step_file_ids),
            format,
            true,
        )?;
    }

    Ok(())
}

pub(crate) fn parse_tier_keyword(raw: &str) -> Option<StorageTier> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "hot" => Some(StorageTier::Hot),
        "warm" => Some(StorageTier::Warm),
        "archive" => Some(StorageTier::Archive),
        _ => None,
    }
}

pub(crate) fn tier_sort_rank(tier: StorageTier) -> u8 {
    match tier {
        StorageTier::Hot => 0,
        StorageTier::Warm => 1,
        StorageTier::Archive => 2,
        StorageTier::Backup => 3,
        StorageTier::Quarantine => 4,
        StorageTier::Inbox => 5,
    }
}

pub(crate) fn demote_target_tier(src: StorageTier, steps: u8) -> Option<StorageTier> {
    match (src, steps) {
        (StorageTier::Hot, 1) => Some(StorageTier::Warm),
        (StorageTier::Hot, 2) => Some(StorageTier::Archive),
        (StorageTier::Warm, 1) => Some(StorageTier::Archive),
        _ => None,
    }
}

/// Return online, unsealed, writable storages in `target_tier` sorted by
/// `(effective_priority DESC, usable_free_bytes DESC, id ASC)`.
pub(crate) fn select_writable_storages_for_tier<'a>(
    cfg: &'a Config,
    target_tier: StorageTier,
    exclude_id: Option<&str>,
) -> Vec<(&'a StorageConfig, u64)> {
    let mut cands: Vec<(&StorageConfig, u64)> = cfg
        .storages
        .iter()
        .filter(|s| {
            s.tier == target_tier
                && s.allows_mutation()
                && !s.sealed
                && s.root.is_dir()
                && exclude_id != Some(s.id.as_str())
        })
        .map(|s| {
            let avail = available_disk_bytes(&s.root).unwrap_or(0);
            let reserve = s.min_free_gb.unwrap_or(0).saturating_mul(1_000_000_000);
            (s, avail.saturating_sub(reserve))
        })
        .collect();
    cands.sort_by(|(a, a_free), (b, b_free)| {
        b.effective_priority()
            .cmp(&a.effective_priority())
            .then_with(|| b_free.cmp(a_free))
            .then_with(|| a.id.cmp(&b.id))
    });
    cands
}

#[derive(Debug, Serialize)]
pub(crate) struct TierListStorageSummary {
    pub(crate) storage_id: String,
    pub(crate) tier: String,
    pub(crate) online: bool,
    pub(crate) sealed: bool,
    pub(crate) priority: i32,
    pub(crate) usable_free_bytes: Option<u64>,
    pub(crate) files: u64,
    pub(crate) bytes: u64,
    pub(crate) folders: Vec<wing_photovault_db::MoveFolderSummary>,
}

#[derive(Debug, Serialize)]
pub(crate) struct TierListTierSummary {
    pub(crate) tier: String,
    pub(crate) storages: usize,
    pub(crate) files: u64,
    pub(crate) bytes: u64,
}

#[derive(Debug, Serialize)]
pub(crate) struct TierListReport {
    pub(crate) tiers: Vec<TierListTierSummary>,
    pub(crate) storages: Vec<TierListStorageSummary>,
}

pub(crate) fn cmd_move_dispatch(
    config_path: &Path,
    args: &MoveArgs,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let from_date = args
        .since
        .as_deref()
        .or(args.date.as_deref())
        .map(normalize_cli_date_from)
        .transpose()?;
    let to_date = args
        .until
        .as_deref()
        .or(args.date.as_deref())
        .map(normalize_cli_date_to)
        .transpose()?;
    validate_cli_date_range(from_date.as_deref(), to_date.as_deref())?;

    if let Some(steps) = args.demote {
        if steps != 1 && steps != 2 {
            anyhow::bail!("--demote must be 1 or 2 (got {steps})");
        }
    }

    let raw_dst = args.to.as_deref().or(args.dst_storage.as_deref());
    if raw_dst.is_some() && args.demote.is_some() {
        anyhow::bail!("cannot combine `--to` / `<DST_STORAGE>` with `--demote`");
    }

    let free_target_bytes: Option<u64> = match (&args.free, args.free_gb) {
        (Some(raw), _) => Some(parse_size_bytes(raw)?),
        (None, Some(gb)) => {
            if !gb.is_finite() || gb <= 0.0 {
                anyhow::bail!("--free-gb must be a positive number");
            }
            Some((gb * 1_000_000_000.0).ceil() as u64)
        }
        (None, None) => None,
    };

    // Auto-route to cascade planner when `--cascade` is set, OR when `--free`/`--free-gb` is given
    // without an explicit destination (`wingpv move ssd_hot_i --free 1TB -n`).
    if !args.list_folders
        && (args.cascade || (free_target_bytes.is_some() && raw_dst.is_none() && args.demote.is_none()))
    {
        let target_bytes = free_target_bytes.ok_or_else(|| {
            anyhow::anyhow!("--cascade requires `--free <SIZE>` (e.g. `--free 1TB`) or `--free-gb <GB>`")
        })?;
        return cmd_move_cascade(config_path, &cfg, args, target_bytes, quiet, format);
    }

    let effective_free_gb = free_target_bytes.map(|b| b as f64 / 1_000_000_000.0);

    // Fail-Closed helpful check: if source explicitly names a backup storage, point to `backup --restore`.
    if let Some(ref raw_src) = args.src_target {
        let maybe_id = raw_src.split(':').next().unwrap_or(raw_src);
        if let Some(st) = cfg.storages.iter().find(|s| s.id == maybe_id) {
            if st.tier == StorageTier::Backup {
                anyhow::bail!(
                    "refusing to move from backup storage '{}' (backups are immutable); for non-destructive copy restore to Hot/Warm/Archive, use `wingpv backup --restore {} --to hot -n`",
                    st.id,
                    raw_src
                );
            }
        }
    }

    // 1. List mode (`-l` / `--list-folders`): supports omitted source (all local tiers), tier name, or `<storage[:path]>`.
    if args.list_folders {
        let src_tier_opt = args.src_target.as_deref().and_then(|raw| {
            if cfg.storages.iter().any(|s| s.id == raw) {
                None
            } else {
                parse_tier_keyword(raw)
            }
        });
        if args.src_target.is_none() || src_tier_opt.is_some() {
            let db = Database::open_read_only(&cfg.general.db_path)?;
            let mut target_storages: Vec<&StorageConfig> = cfg
                .storages
                .iter()
                .filter(|s| {
                    matches!(s.tier, StorageTier::Hot | StorageTier::Warm | StorageTier::Archive)
                        && src_tier_opt.map(|t| s.tier == t).unwrap_or(true)
                })
                .collect();
            target_storages.sort_by(|a, b| {
                tier_sort_rank(a.tier)
                    .cmp(&tier_sort_rank(b.tier))
                    .then_with(|| b.effective_priority().cmp(&a.effective_priority()))
                    .then_with(|| a.id.cmp(&b.id))
            });

            let mut storage_rows = Vec::new();
            let mut tier_totals: std::collections::BTreeMap<u8, (String, usize, u64, u64)> =
                std::collections::BTreeMap::new();

            for st in target_storages {
                let cands = db.select_move_candidates_range(
                    &st.id,
                    None,
                    args.year.as_deref(),
                    from_date.as_deref(),
                    to_date.as_deref(),
                )?;
                let folders = wing_photovault_db::summarize_move_folders(&cands);
                let files: u64 = folders.iter().map(|f| f.files).sum();
                let bytes: u64 = folders.iter().map(|f| f.bytes).sum();
                let online = st.root.is_dir();
                let usable_free_bytes = if online {
                    available_disk_bytes(&st.root).map(|av| {
                        av.saturating_sub(st.min_free_gb.unwrap_or(0).saturating_mul(1_000_000_000))
                    })
                } else {
                    None
                };
                let rank = tier_sort_rank(st.tier);
                let entry = tier_totals
                    .entry(rank)
                    .or_insert_with(|| (st.tier.to_string(), 0, 0, 0));
                entry.1 += 1;
                entry.2 += files;
                entry.3 += bytes;

                storage_rows.push(TierListStorageSummary {
                    storage_id: st.id.clone(),
                    tier: st.tier.to_string(),
                    online,
                    sealed: st.sealed,
                    priority: st.effective_priority(),
                    usable_free_bytes,
                    files,
                    bytes,
                    folders,
                });
            }

            let tiers: Vec<TierListTierSummary> = tier_totals
                .into_values()
                .map(|(tier, storages, files, bytes)| TierListTierSummary {
                    tier,
                    storages,
                    files,
                    bytes,
                })
                .collect();

            let report = TierListReport {
                tiers,
                storages: storage_rows,
            };

            match format {
                OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
                OutputFormat::Jsonl => {
                    for s in &report.storages {
                        println!("{}", serde_json::to_string(s)?);
                    }
                }
                OutputFormat::Text => {
                    println!("Tier Distribution (Hot / Warm / Archive):");
                    for t in &report.tiers {
                        println!(
                            "  - {:<7} ({} storages): {:>7} files  {:>10}",
                            t.tier.to_ascii_uppercase(),
                            t.storages,
                            t.files,
                            human_bytes(t.bytes)
                        );
                    }
                    for s in &report.storages {
                        let status_tag = if !s.online {
                            " [OFFLINE]".to_string()
                        } else if s.sealed {
                            " [SEALED]".to_string()
                        } else if let Some(free) = s.usable_free_bytes {
                            format!(" [free={}]", human_bytes(free))
                        } else {
                            String::new()
                        };
                        println!(
                            "\n[{}] tier={} prio={}{}  ({} folders, {} files, {}):",
                            s.storage_id,
                            s.tier,
                            s.priority,
                            status_tag,
                            s.folders.len(),
                            s.files,
                            human_bytes(s.bytes)
                        );
                        for f in &s.folders {
                            let b_pct = if f.files == 0 {
                                100.0
                            } else {
                                (f.backed_up_files as f64 / f.files as f64) * 100.0
                            };
                            let oldest = f
                                .oldest_captured_at
                                .as_deref()
                                .map(|ts| &ts[..10.min(ts.len())])
                                .unwrap_or("-");
                            let pin_tag = if f.pinned_files > 0 {
                                format!("  pinned={}", f.pinned_files)
                            } else {
                                String::new()
                            };
                            println!(
                                "  - {:<28} {:>6} files {:>10}  backed={:>5.1}%  oldest={}{}",
                                f.folder,
                                f.files,
                                human_bytes(f.bytes),
                                b_pct,
                                oldest,
                                pin_tag
                            );
                        }
                    }
                }
            }
            return Ok(());
        }

        // Single storage list
        let (resolved_from, resolved_prefix) = resolve_storage_and_path_target(
            config_path,
            args.src_target.as_deref(),
            None,
            None,
        )?;
        let from_storage_id = resolved_from.context(
            "move requires a source storage or tier (or omit with `-l` for cross-tier summary)",
        )?;
        return cmd_move(
            config_path,
            MoveOpts {
                from_storage_id: &from_storage_id,
                to_storage_id: None,
                list_folders: true,
                path_prefix: resolved_prefix.as_deref(),
                year: args.year.as_deref(),
                from_date: from_date.as_deref(),
                to_date: to_date.as_deref(),
                older_than_days: args.older_than_days,
                free_gb: args.free_gb,
                allow_unbacked: args.allow_unbacked,
                include_pinned: args.include_pinned,
                workers_override: args.workers,
                yes: args.yes,
                dry_run: args.dry_run,
                quiet,
            },
            format,
        );
    }

    // 2. Determine destination mode: explicit storage ID, target tier keyword, or `--demote N`.
    let dst_explicit_storage: Option<&StorageConfig> =
        raw_dst.and_then(|d| cfg.storages.iter().find(|s| s.id == d));
    let dst_tier_opt: Option<StorageTier> = if dst_explicit_storage.is_some() {
        None
    } else {
        raw_dst.and_then(parse_tier_keyword)
    };
    if let Some(d) = raw_dst {
        if dst_explicit_storage.is_none() && dst_tier_opt.is_none() {
            anyhow::bail!(
                "destination '{d}' is neither a configured storage ID nor a tier (`hot`, `warm`, `archive`)"
            );
        }
    }
    if raw_dst.is_none() && args.demote.is_none() {
        anyhow::bail!(
            "specify destination (`--to <STORAGE|hot|warm|archive>`, positional `<DST_STORAGE>`, or `--demote [1|2]`), or pass `-l` to list"
        );
    }

    // 3. Resolve source storage(s) + optional path prefix.
    let mut source_entries: Vec<(&StorageConfig, Option<String>)> = Vec::new();
    let src_was_omitted_or_tier: bool;
    if let Some(ref raw_src) = args.src_target {
        if let Some(st) = cfg.storages.iter().find(|s| s.id == *raw_src) {
            source_entries.push((st, None));
            src_was_omitted_or_tier = false;
        } else if let Some(src_tier) = parse_tier_keyword(raw_src) {
            src_was_omitted_or_tier = true;
            for st in &cfg.storages {
                if st.tier == src_tier && st.allows_mutation() && st.root.is_dir() {
                    source_entries.push((st, None));
                }
            }
            if source_entries.is_empty() {
                anyhow::bail!("no online writable storages found in tier '{src_tier}'");
            }
        } else {
            let (resolved_from, resolved_prefix) = resolve_storage_and_path_target(
                config_path,
                Some(raw_src.as_str()),
                None,
                None,
            )?;
            let from_id = resolved_from.with_context(|| {
                format!("could not resolve source storage from '{raw_src}'")
            })?;
            let st = cfg
                .storages
                .iter()
                .find(|s| s.id == from_id)
                .with_context(|| format!("source storage '{from_id}' is not configured"))?;
            source_entries.push((st, resolved_prefix));
            src_was_omitted_or_tier = false;
        }
    } else {
        // Omitted source: requires a date/year/age filter to prevent accidental whole-tier evacuation.
        if args.year.is_none()
            && from_date.is_none()
            && to_date.is_none()
            && args.older_than_days.is_none()
        {
            anyhow::bail!(
                "omitting source storage requires a filter (`--year`, `--date`, `--since`/`--until`, or `--older-than-days`), or pass `-l` to list"
            );
        }
        src_was_omitted_or_tier = true;
        for st in &cfg.storages {
            if !matches!(st.tier, StorageTier::Hot | StorageTier::Warm | StorageTier::Archive)
                || !st.allows_mutation()
                || !st.root.is_dir()
            {
                continue;
            }
            if let Some(dst_tier) = dst_tier_opt {
                if st.tier == dst_tier {
                    continue;
                }
            }
            if let Some(dst_st) = dst_explicit_storage {
                if st.id == dst_st.id {
                    continue;
                }
            }
            if let Some(steps) = args.demote {
                if demote_target_tier(st.tier, steps).is_none() {
                    continue;
                }
            }
            source_entries.push((st, None));
        }
        source_entries.sort_by(|(a, _), (b, _)| {
            tier_sort_rank(a.tier)
                .cmp(&tier_sort_rank(b.tier))
                .then_with(|| b.effective_priority().cmp(&a.effective_priority()))
                .then_with(|| a.id.cmp(&b.id))
        });
    }

    if source_entries.is_empty() {
        anyhow::bail!("no eligible online writable source storages matched");
    }

    // 4. Snapshot-plan ALL source batches up front before mutating anything so files moved
    //    in an earlier tier step (e.g. HOT -> WARM) are NEVER re-selected in a later step
    //    (e.g. WARM -> ARCHIVE) during the same command, and dry-run matches execution 1:1.
    struct PlannedMoveBatch {
        from_storage_id: String,
        to_storage_id: String,
        path_prefix: Option<String>,
        allowed_file_ids: Option<std::collections::HashSet<i64>>,
    }

    let mut planned_batches: Vec<PlannedMoveBatch> = Vec::new();
    let mut seen_file_ids: std::collections::HashSet<i64> = std::collections::HashSet::new();
    let mut tier_free_sim: std::collections::HashMap<String, u64> = cfg
        .storages
        .iter()
        .filter(|s| {
            matches!(s.tier, StorageTier::Hot | StorageTier::Warm | StorageTier::Archive)
                && s.allows_mutation()
                && !s.sealed
                && s.root.is_dir()
        })
        .map(|s| {
            let avail = available_disk_bytes(&s.root).unwrap_or(0);
            let reserve = s.min_free_gb.unwrap_or(0).saturating_mul(1_000_000_000);
            (s.id.clone(), avail.saturating_sub(reserve))
        })
        .collect();

    {
        let db_ro = Database::open_read_only(&cfg.general.db_path)?;
        for (src_st, path_prefix) in source_entries {
            let resolved_dst_tier: Option<StorageTier> = if let Some(steps) = args.demote {
                match demote_target_tier(src_st.tier, steps) {
                    Some(t) => Some(t),
                    None => {
                        if src_was_omitted_or_tier {
                            continue;
                        }
                        anyhow::bail!(
                            "cannot demote storage '{}' (tier={}) by {} step(s)",
                            src_st.id,
                            src_st.tier,
                            steps
                        );
                    }
                }
            } else {
                dst_tier_opt
            };

            let probe = db_ro.select_move_candidates_range(
                &src_st.id,
                path_prefix.as_deref(),
                args.year.as_deref(),
                from_date.as_deref(),
                to_date.as_deref(),
            )?;
            let mut batch_ids: std::collections::HashSet<i64> = std::collections::HashSet::new();
            let mut needed_bytes = 0u64;
            for c in &probe {
                if seen_file_ids.insert(c.file_id) {
                    batch_ids.insert(c.file_id);
                    needed_bytes = needed_bytes.saturating_add(c.byte_size.max(0) as u64);
                }
            }
            if src_was_omitted_or_tier && batch_ids.is_empty() {
                continue;
            }

            let chosen_dst_id = if let Some(dst_tier) = resolved_dst_tier {
                let dst_cands = select_writable_storages_for_tier(&cfg, dst_tier, Some(&src_st.id));
                if dst_cands.is_empty() {
                    anyhow::bail!(
                        "no online, unsealed, writable destination storage available in tier '{}' (Fail Closed)",
                        dst_tier
                    );
                }
                let chosen = dst_cands
                    .iter()
                    .find(|(st, _)| tier_free_sim.get(&st.id).copied().unwrap_or(0) >= needed_bytes)
                    .or_else(|| {
                        dst_cands
                            .iter()
                            .max_by_key(|(st, _)| tier_free_sim.get(&st.id).copied().unwrap_or(0))
                    })
                    .map(|(st, _)| *st)
                    .unwrap();
                if let Some(slot) = tier_free_sim.get_mut(&chosen.id) {
                    *slot = slot.saturating_sub(needed_bytes);
                }
                if let Some(slot) = tier_free_sim.get_mut(&src_st.id) {
                    *slot = slot.saturating_add(needed_bytes);
                }
                chosen.id.clone()
            } else {
                dst_explicit_storage.unwrap().id.clone()
            };

            planned_batches.push(PlannedMoveBatch {
                from_storage_id: src_st.id.clone(),
                to_storage_id: chosen_dst_id,
                path_prefix,
                allowed_file_ids: Some(batch_ids),
            });
        }
    }

    if planned_batches.is_empty() {
        match format {
            OutputFormat::Json => {
                #[derive(Serialize)]
                struct EmptyMultiMoveReport {
                    dry_run: bool,
                    total_actionable_files: usize,
                    total_moved: usize,
                    batches: Vec<MoveReport>,
                }
                println!(
                    "{}",
                    serde_json::to_string_pretty(&EmptyMultiMoveReport {
                        dry_run: args.dry_run,
                        total_actionable_files: 0,
                        total_moved: 0,
                        batches: Vec::new(),
                    })?
                );
            }
            OutputFormat::Jsonl => {}
            OutputFormat::Text => {
                println!("No matching files found to move.");
            }
        }
        return Ok(());
    }

    let aggregate_json = matches!(format, OutputFormat::Json) && planned_batches.len() > 1;
    let mut collected_reports: Vec<MoveReport> = Vec::with_capacity(planned_batches.len());

    for batch in &planned_batches {
        let report = execute_move_internal(
            config_path,
            MoveOpts {
                from_storage_id: &batch.from_storage_id,
                to_storage_id: Some(&batch.to_storage_id),
                list_folders: false,
                path_prefix: batch.path_prefix.as_deref(),
                year: args.year.as_deref(),
                from_date: from_date.as_deref(),
                to_date: to_date.as_deref(),
                older_than_days: args.older_than_days,
                free_gb: effective_free_gb,
                allow_unbacked: args.allow_unbacked,
                include_pinned: args.include_pinned,
                workers_override: args.workers,
                yes: args.yes,
                dry_run: args.dry_run,
                quiet,
            },
            batch.allowed_file_ids.as_ref(),
            format,
            !aggregate_json,
        )?;
        if aggregate_json {
            collected_reports.push(report);
        }
    }

    if aggregate_json {
        #[derive(Serialize)]
        struct MultiMoveReport {
            dry_run: bool,
            total_actionable_files: usize,
            total_actionable_bytes: u64,
            total_moved: usize,
            total_moved_bytes: u64,
            total_conflicts: usize,
            total_errors: usize,
            batches: Vec<MoveReport>,
        }
        let multi = MultiMoveReport {
            dry_run: args.dry_run,
            total_actionable_files: collected_reports.iter().map(|r| r.actionable_files).sum(),
            total_actionable_bytes: collected_reports.iter().map(|r| r.actionable_bytes).sum(),
            total_moved: collected_reports.iter().map(|r| r.moved).sum(),
            total_moved_bytes: collected_reports.iter().map(|r| r.moved_bytes).sum(),
            total_conflicts: collected_reports.iter().map(|r| r.conflicts).sum(),
            total_errors: collected_reports.iter().map(|r| r.errors).sum(),
            batches: collected_reports,
        };
        println!("{}", serde_json::to_string_pretty(&multi)?);
    }
    Ok(())
}

pub(crate) struct MoveOpts<'a> {
    pub(crate) from_storage_id: &'a str,
    pub(crate) to_storage_id: Option<&'a str>,
    pub(crate) list_folders: bool,
    pub(crate) path_prefix: Option<&'a str>,
    pub(crate) year: Option<&'a str>,
    pub(crate) from_date: Option<&'a str>,
    pub(crate) to_date: Option<&'a str>,
    pub(crate) older_than_days: Option<u64>,
    pub(crate) free_gb: Option<f64>,
    pub(crate) allow_unbacked: bool,
    pub(crate) include_pinned: bool,
    pub(crate) workers_override: Option<usize>,
    pub(crate) yes: bool,
    pub(crate) dry_run: bool,
    pub(crate) quiet: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct MoveItemResult {
    pub(crate) file_id: i64,
    pub(crate) asset_id: Option<i64>,
    pub(crate) rel_path: String,
    pub(crate) byte_size: u64,
    pub(crate) status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct MoveReport {
    pub(crate) dry_run: bool,
    pub(crate) from_storage_id: String,
    pub(crate) to_storage_id: String,
    pub(crate) selected_folders: Vec<wing_photovault_db::MoveFolderSummary>,
    pub(crate) actionable_files: usize,
    pub(crate) actionable_bytes: u64,
    pub(crate) moved: usize,
    pub(crate) moved_bytes: u64,
    pub(crate) skipped_unbacked: usize,
    pub(crate) skipped_pinned: usize,
    pub(crate) conflicts: usize,
    pub(crate) errors: usize,
    pub(crate) elapsed_ms: u128,
    pub(crate) items: Vec<MoveItemResult>,
}


pub(crate) fn cmd_move(config_path: &Path, opts: MoveOpts<'_>, format: OutputFormat) -> Result<()> {
    let _ = execute_move_internal(config_path, opts, None, format, true)?;
    Ok(())
}

pub(crate) fn execute_move_internal(
    config_path: &Path,
    opts: MoveOpts<'_>,
    allowed_file_ids: Option<&std::collections::HashSet<i64>>,
    format: OutputFormat,
    print_report: bool,
) -> Result<MoveReport> {
    let started = Instant::now();
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let Some(src_storage) = cfg.storages.iter().find(|s| s.id == opts.from_storage_id) else {
        anyhow::bail!(
            "source storage '{}' is not configured in {}",
            opts.from_storage_id,
            config_path.display()
        );
    };

    if opts.list_folders {
        let db = Database::open_read_only(&cfg.general.db_path)?;
        let cands = db.select_move_candidates_range(
            &src_storage.id,
            opts.path_prefix,
            opts.year,
            opts.from_date,
            opts.to_date,
        )?;
        let folders = wing_photovault_db::summarize_move_folders(&cands);
        match format {
            OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&folders)?),
            OutputFormat::Jsonl => {
                for f in &folders {
                    println!("{}", serde_json::to_string(f)?);
                }
            }
            OutputFormat::Text => {
                let total_bytes: u64 = folders.iter().map(|f| f.bytes).sum();
                let total_files: u64 = folders.iter().map(|f| f.files).sum();
                println!(
                    "Folders on [{}] ({} folders, {} files, {}, oldest-first):",
                    src_storage.id,
                    folders.len(),
                    total_files,
                    human_bytes(total_bytes)
                );
                for f in &folders {
                    let b_pct = if f.files == 0 {
                        100.0
                    } else {
                        (f.backed_up_files as f64 / f.files as f64) * 100.0
                    };
                    let oldest = f
                        .oldest_captured_at
                        .as_deref()
                        .map(|s| &s[..10.min(s.len())])
                        .unwrap_or("-");
                    let pin_tag = if f.pinned_files > 0 {
                        format!("  pinned={}", f.pinned_files)
                    } else {
                        String::new()
                    };
                    println!(
                        "  - {:<28} {:>6} files {:>10}  backed={:>5.1}%  oldest={}{}",
                        f.folder,
                        f.files,
                        human_bytes(f.bytes),
                        b_pct,
                        oldest,
                        pin_tag
                    );
                }
            }
        }
        return Ok(MoveReport {
            dry_run: true,
            from_storage_id: src_storage.id.clone(),
            to_storage_id: String::new(),
            selected_folders: folders,
            actionable_files: 0,
            actionable_bytes: 0,
            moved: 0,
            moved_bytes: 0,
            skipped_unbacked: 0,
            skipped_pinned: 0,
            conflicts: 0,
            errors: 0,
            elapsed_ms: started.elapsed().as_millis(),
            items: Vec::new(),
        });
    }

    let Some(dst_id) = opts.to_storage_id else {
        anyhow::bail!("--to <DEST_STORAGE_ID> is required unless --list-folders is specified");
    };
    if dst_id == opts.from_storage_id {
        anyhow::bail!("source and destination storages must be different");
    }
    let Some(dst_storage) = cfg.storages.iter().find(|s| s.id == dst_id) else {
        anyhow::bail!(
            "destination storage '{dst_id}' is not configured in {}",
            config_path.display()
        );
    };

    // Fail Closed: never move from or to read_only / external / backup / quarantine storages.
    for (label, st) in [("source", src_storage), ("destination", dst_storage)] {
        if !st.allows_mutation()
            || st.tier == StorageTier::Backup
            || st.tier == StorageTier::Quarantine
        {
            anyhow::bail!(
                "refusing tier move: {label} storage '{}' is not a writable Hot/Warm/Archive storage (tier={}, access_mode={}, backup_mode={})",
                st.id,
                st.tier,
                st.access_mode,
                st.backup_mode
            );
        }
        if !st.root.is_dir() {
            anyhow::bail!(
                "{label} storage '{}' root is offline/inaccessible: {}",
                st.id,
                st.root.display()
            );
        }
    }

    if opts.path_prefix.is_none()
        && opts.year.is_none()
        && opts.from_date.is_none()
        && opts.to_date.is_none()
        && opts.older_than_days.is_none()
        && opts.free_gb.is_none()
    {
        anyhow::bail!(
            "specify at least one selection filter: `<storage:path>`, `--year`, `--date`, `--since`/`--until`, `--older-than-days`, or `--free-gb` (or use `-l` to inspect)"
        );
    }
    if let Some(gb) = opts.free_gb {
        if !gb.is_finite() || gb <= 0.0 {
            anyhow::bail!("--free-gb must be a positive number");
        }
    }
    if let Some(0) = opts.workers_override {
        anyhow::bail!("--workers must be >= 1");
    }

    let mut db = if opts.dry_run {
        Database::open_read_only(&cfg.general.db_path)?
    } else {
        let db = Database::open(&cfg.general.db_path)?;
        db.upsert_host(&cfg.host.id, &cfg.host.name, current_host_os())?;
        db.upsert_storage(src_storage, &cfg.host.id, StorageStatus::Online)?;
        db.upsert_storage(dst_storage, &cfg.host.id, StorageStatus::Online)?;
        db
    };

    // Enforce volume_id identity on BOTH source and destination storages (Fail Closed)
    for (label, st) in [("source", src_storage), ("destination", dst_storage)] {
        let expected_vid = st
            .volume_id
            .clone()
            .or_else(|| db.get_storage_volume_id(&st.id).ok().flatten());
        match verify_volume_identity(&st.root, expected_vid.as_deref()) {
            VolumeCheck::Matched(_) | VolumeCheck::Unconstrained { .. } => {}
            VolumeCheck::MissingMarker { expected } => {
                anyhow::bail!(
                    "{label} storage '{}' is missing .wing-volume-id marker (expected '{}'); refusing move (Fail Closed)",
                    st.id,
                    expected
                );
            }
            VolumeCheck::Mismatch { expected, found } => {
                anyhow::bail!(
                    "{label} storage '{}' has wrong volume mounted (expected '{}', found '{}'); refusing move (Fail Closed)",
                    st.id,
                    expected,
                    found
                );
            }
        }
    }

    let mut all_cands = db.select_move_candidates_range(
        &src_storage.id,
        opts.path_prefix,
        opts.year,
        opts.from_date,
        opts.to_date,
    )?;
    if let Some(allowed) = allowed_file_ids {
        all_cands.retain(|c| allowed.contains(&c.file_id));
    }
    let cutoff_date = opts.older_than_days.map(|days| {
        (chrono::Utc::now() - chrono::Duration::days(days as i64))
            .format("%Y-%m-%d")
            .to_string()
    });

    let protect_pinned = src_storage.tier == StorageTier::Hot && !opts.include_pinned;
    let mut skipped_unbacked = 0usize;
    let mut skipped_pinned = 0usize;
    let mut eligible: Vec<wing_photovault_db::MoveCandidateRow> = Vec::new();
    for c in all_cands {
        if protect_pinned && c.is_hot_pinned {
            skipped_pinned += 1;
            continue;
        }
        if !opts.allow_unbacked && !c.is_backed_up {
            skipped_unbacked += 1;
            continue;
        }
        eligible.push(c);
    }

    let mut folder_summaries = wing_photovault_db::summarize_move_folders(&eligible);
    if let Some(ref cutoff) = cutoff_date {
        folder_summaries.retain(|f| {
            f.newest_captured_at
                .as_deref()
                .map(|ts| &ts[..10.min(ts.len())] <= cutoff.as_str())
                .unwrap_or(false)
        });
    }

    if let Some(gb) = opts.free_gb {
        let target_bytes = (gb * 1_000_000_000.0) as u64;
        let mut acc = 0u64;
        let mut picked = Vec::new();
        for f in folder_summaries {
            if acc >= target_bytes {
                break;
            }
            acc = acc.saturating_add(f.bytes);
            picked.push(f);
        }
        folder_summaries = picked;
    }

    let chosen_folders: std::collections::HashSet<&str> = folder_summaries
        .iter()
        .map(|f| f.folder.as_str())
        .collect();
    let actionable: Vec<wing_photovault_db::MoveCandidateRow> = eligible
        .into_iter()
        .filter(|c| chosen_folders.contains(c.folder.as_str()))
        .collect();
    let actionable_bytes: u64 = actionable.iter().map(|c| c.byte_size.max(0) as u64).sum();

    let mut report = MoveReport {
        dry_run: opts.dry_run,
        from_storage_id: src_storage.id.clone(),
        to_storage_id: dst_storage.id.clone(),
        selected_folders: folder_summaries,
        actionable_files: actionable.len(),
        actionable_bytes,
        moved: 0,
        moved_bytes: 0,
        skipped_unbacked,
        skipped_pinned,
        conflicts: 0,
        errors: 0,
        elapsed_ms: 0,
        items: Vec::new(),
    };

    if opts.dry_run || actionable.is_empty() {
        for c in &actionable {
            report.items.push(MoveItemResult {
                file_id: c.file_id,
                asset_id: c.asset_id,
                rel_path: c.rel_path.clone(),
                byte_size: c.byte_size.max(0) as u64,
                status: "would_move".into(),
                detail: None,
            });
        }
        report.elapsed_ms = started.elapsed().as_millis();
        if print_report {
            print_move_report(&report, format)?;
        }
        return Ok(report);
    }

    if !opts.yes {
        if !matches!(format, OutputFormat::Text) {
            anyhow::bail!(
                "structured output mode (`--format json|jsonl`) requires `--yes` to execute move without interactive prompt (Fail Closed)"
            );
        }
        if !ux::confirm_yes_no(&format!(
            "[{}] -> [{}] へ {} フォルダ / {} ファイル（{}）を移動しますか？（コピー検証後に元ファイルを削除します）",
            src_storage.id,
            dst_storage.id,
            report.selected_folders.len(),
            actionable.len(),
            human_bytes(actionable_bytes)
        ))? {
            eprintln!("移動をキャンセルしました。");
            return Ok(report);
        }
    }

    let default_workers = cfg
        .performance
        .workers_for_storage(src_storage)
        .min(cfg.performance.workers_for_storage(dst_storage))
        .max(1);
    let workers = opts
        .workers_override
        .map(|n| n.clamp(1, 64))
        .unwrap_or(default_workers);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()
        .context("failed to build move worker pool")?;

    let op_group_id = format!("move-{}", chrono::Utc::now().timestamp_millis());
    let total = actionable.len() as u64;
    let pb = if opts.quiet || total == 0 {
        ProgressBar::hidden()
    } else {
        let p = ProgressBar::with_draw_target(Some(total), ProgressDrawTarget::stderr());
        p.set_style(
            ProgressStyle::with_template(
                "[{elapsed_precise}] move {pos}/{len} ({percent}%) {msg} ETA {eta}",
            )
            .unwrap_or_else(|_| ProgressStyle::default_bar()),
        );
        p
    };

    let bytes_moved_atomic = AtomicU64::new(0);
    let moved_count_atomic = AtomicU64::new(0);

    struct MoveJob {
        cand: wing_photovault_db::MoveCandidateRow,
        journal_id: i64,
        src_abs: PathBuf,
        dst_abs: PathBuf,
        algo: HashAlgorithm,
    }

    let mut jobs: Vec<MoveJob> = Vec::with_capacity(actionable.len());
    for cand in actionable {
        let src_abs = match safe_join_rel_path(&src_storage.root, &cand.rel_path, false) {
            Ok(p) => p,
            Err(err) => {
                report.errors += 1;
                report.items.push(MoveItemResult {
                    file_id: cand.file_id,
                    asset_id: cand.asset_id,
                    rel_path: cand.rel_path,
                    byte_size: cand.byte_size.max(0) as u64,
                    status: "error".into(),
                    detail: Some(err),
                });
                continue;
            }
        };
        let dst_abs = match safe_join_rel_path(&dst_storage.root, &cand.rel_path, false) {
            Ok(p) => p,
            Err(err) => {
                report.errors += 1;
                report.items.push(MoveItemResult {
                    file_id: cand.file_id,
                    asset_id: cand.asset_id,
                    rel_path: cand.rel_path,
                    byte_size: cand.byte_size.max(0) as u64,
                    status: "error".into(),
                    detail: Some(err),
                });
                continue;
            }
        };
        let jid = db.insert_journal_entry(&JournalEntryInput {
            op_group_id: op_group_id.clone(),
            op_type: "move".to_string(),
            state: "planned".to_string(),
            host_id: Some(cfg.host.id.clone()),
            asset_id: cand.asset_id,
            file_id: Some(cand.file_id),
            src_storage_id: Some(src_storage.id.clone()),
            src_rel_path: Some(cand.rel_path.clone()),
            dst_storage_id: Some(dst_storage.id.clone()),
            dst_rel_path: Some(cand.rel_path.clone()),
            expected_algo: Some(cand.hash_algo.clone()),
            expected_hash: cand.hash_hex.clone(),
            actual_hash: None,
            byte_size: Some(cand.byte_size),
            error_message: None,
        })?;
        let algo = match cand.hash_algo.as_str() {
            "sha256" => HashAlgorithm::Sha256,
            _ => HashAlgorithm::Blake3,
        };
        jobs.push(MoveJob {
            cand,
            journal_id: jid,
            src_abs,
            dst_abs,
            algo,
        });
    }

    // Process in bounded chunks so DB commits & source removals stay incremental and resumable
    let chunk_size = 64usize;
    let mut job_iter = jobs.into_iter();
    loop {
        let chunk: Vec<MoveJob> = job_iter.by_ref().take(chunk_size).collect();
        if chunk.is_empty() {
            break;
        }
        let copied_chunk: Vec<(MoveJob, VerifiedCopyResult)> = pool.install(|| {
            chunk
                .into_par_iter()
                .map(|job| {
                    let res = verified_copy_file(
                        &job.src_abs,
                        &job.dst_abs,
                        job.algo,
                        job.cand.hash_hex.as_deref(),
                        false,
                    );
                    if matches!(res.status, CopyStatus::Copied | CopyStatus::SkippedIdentical) {
                        moved_count_atomic.fetch_add(1, Ordering::Relaxed);
                        bytes_moved_atomic.fetch_add(res.byte_size, Ordering::Relaxed);
                    }
                    pb.inc(1);
                    let elapsed_s = started.elapsed().as_secs_f64().max(0.001);
                    let b = bytes_moved_atomic.load(Ordering::Relaxed);
                    pb.set_message(format!(
                        "moved={} ({}, {:.1} MB/s)",
                        moved_count_atomic.load(Ordering::Relaxed),
                        human_bytes(b),
                        (b as f64 / 1_000_000.0) / elapsed_s
                    ));
                    (job, res)
                })
                .collect()
        });

        for (job, copy_res) in copied_chunk {
            match copy_res.status {
                CopyStatus::Copied | CopyStatus::SkippedIdentical => {
                    // Destination is written, flushed, and hash-verified; record 'verified' before removing source
                    let Some(verified_hash) = copy_res
                        .hash_hex
                        .as_deref()
                        .or(job.cand.hash_hex.as_deref())
                    else {
                        let msg = format!(
                            "missing verified hash before source removal for {} (Fail Closed)",
                            job.src_abs.display()
                        );
                        let _ = db.update_journal_state(
                            job.journal_id,
                            "failed",
                            None,
                            Some(&msg),
                        );
                        report.errors += 1;
                        report.items.push(MoveItemResult {
                            file_id: job.cand.file_id,
                            asset_id: job.cand.asset_id,
                            rel_path: job.cand.rel_path,
                            byte_size: job.cand.byte_size.max(0) as u64,
                            status: "error".into(),
                            detail: Some(msg),
                        });
                        continue;
                    };
                    db.update_journal_state(job.journal_id, "verified", Some(verified_hash), None)?;

                    // Spec 12.1 Step 7: re-verify source right before deleting it so external edits
                    // or replacements during/after copy are never lost.
                    match verify_source_before_delete(
                        &job.src_abs,
                        &job.dst_abs,
                        job.algo,
                        verified_hash,
                    ) {
                        SourcePreDeleteCheck::Match => {}
                        SourcePreDeleteCheck::Modified {
                            actual_hash: current_hash,
                            reason,
                        } => {
                            let _ = db.update_journal_state(
                                job.journal_id,
                                "failed",
                                Some(&current_hash),
                                Some(&reason),
                            );
                            report.conflicts += 1;
                            report.items.push(MoveItemResult {
                                file_id: job.cand.file_id,
                                asset_id: job.cand.asset_id,
                                rel_path: job.cand.rel_path,
                                byte_size: job.cand.byte_size.max(0) as u64,
                                status: "conflict".into(),
                                detail: Some(reason),
                            });
                            continue;
                        }
                        SourcePreDeleteCheck::Error(msg) => {
                            let _ = db.update_journal_state(
                                job.journal_id,
                                "failed",
                                Some(verified_hash),
                                Some(&msg),
                            );
                            report.errors += 1;
                            report.items.push(MoveItemResult {
                                file_id: job.cand.file_id,
                                asset_id: job.cand.asset_id,
                                rel_path: job.cand.rel_path,
                                byte_size: job.cand.byte_size.max(0) as u64,
                                status: "error".into(),
                                detail: Some(msg),
                            });
                            continue;
                        }
                    }

                    match std::fs::remove_file(&job.src_abs) {
                        Ok(()) => {
                            prune_empty_parent_dirs(&job.src_abs, &src_storage.root);
                            db.commit_moved_file(
                                job.cand.file_id,
                                &dst_storage.id,
                                &job.cand.rel_path,
                                job.journal_id,
                            )?;
                            let sz = job.cand.byte_size.max(0) as u64;
                            report.moved += 1;
                            report.moved_bytes += sz;
                            report.items.push(MoveItemResult {
                                file_id: job.cand.file_id,
                                asset_id: job.cand.asset_id,
                                rel_path: job.cand.rel_path,
                                byte_size: sz,
                                status: "moved".into(),
                                detail: None,
                            });
                        }
                        Err(err) => {
                            let msg = format!(
                                "destination verified, but failed to remove source {}: {err}",
                                job.src_abs.display()
                            );
                            let _ = db.update_journal_state(
                                job.journal_id,
                                "failed",
                                Some(verified_hash),
                                Some(&msg),
                            );
                            report.errors += 1;
                            report.items.push(MoveItemResult {
                                file_id: job.cand.file_id,
                                asset_id: job.cand.asset_id,
                                rel_path: job.cand.rel_path,
                                byte_size: job.cand.byte_size.max(0) as u64,
                                status: "error".into(),
                                detail: Some(msg),
                            });
                        }
                    }
                }
                CopyStatus::ConflictDifferentContent => {
                    let _ = db.update_journal_state(
                        job.journal_id,
                        "failed",
                        None,
                        copy_res.detail.as_deref(),
                    );
                    report.conflicts += 1;
                    report.items.push(MoveItemResult {
                        file_id: job.cand.file_id,
                        asset_id: job.cand.asset_id,
                        rel_path: job.cand.rel_path,
                        byte_size: job.cand.byte_size.max(0) as u64,
                        status: "conflict".into(),
                        detail: copy_res.detail,
                    });
                }
                _ => {
                    let _ = db.update_journal_state(
                        job.journal_id,
                        "failed",
                        None,
                        copy_res.detail.as_deref(),
                    );
                    report.errors += 1;
                    report.items.push(MoveItemResult {
                        file_id: job.cand.file_id,
                        asset_id: job.cand.asset_id,
                        rel_path: job.cand.rel_path,
                        byte_size: job.cand.byte_size.max(0) as u64,
                        status: "error".into(),
                        detail: copy_res.detail,
                    });
                }
            }
        }
    }
    pb.finish_and_clear();

    if report.moved > 0 {
        refresh_summaries_with_spinner(&db, opts.quiet);
    }

    report.elapsed_ms = started.elapsed().as_millis();
    if print_report {
        print_move_report(&report, format)?;
    }
    Ok(report)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CascadeAuthDecision {
    Authorized,
    NeedInteractiveConfirm { has_evictions: bool },
}

pub(crate) fn evaluate_cascade_authorization(
    has_archive_evictions: bool,
    evict_count: usize,
    yes: bool,
    evict_backed_archive: bool,
    is_interactive_tty: bool,
    format: OutputFormat,
) -> Result<CascadeAuthDecision> {
    if has_archive_evictions && !evict_backed_archive {
        anyhow::bail!(
            "ARCHIVE is full and requires releasing {evict_count} backed-up archive folder(s); pass `--evict-backed-archive` to authorize local release (Fail Closed)"
        );
    }
    if yes {
        return Ok(CascadeAuthDecision::Authorized);
    }
    if !is_interactive_tty {
        anyhow::bail!(
            "non-interactive environment requires `--yes` to execute cascade move (Fail Closed)"
        );
    }
    if !matches!(format, OutputFormat::Text) {
        anyhow::bail!(
            "structured output mode (`--format json|jsonl`) requires `--yes` to execute cascade move without interactive prompt (Fail Closed)"
        );
    }
    Ok(CascadeAuthDecision::NeedInteractiveConfirm {
        has_evictions: has_archive_evictions,
    })
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SourcePreDeleteCheck {
    Match,
    Modified { actual_hash: String, reason: String },
    Error(String),
}

pub(crate) fn verify_source_before_delete(
    src_abs: &Path,
    dst_abs: &Path,
    algo: HashAlgorithm,
    verified_dst_hash: &str,
) -> SourcePreDeleteCheck {
    if let (Ok(cs), Ok(cd)) = (std::fs::canonicalize(src_abs), std::fs::canonicalize(dst_abs)) {
        if cs == cd {
            return SourcePreDeleteCheck::Modified {
                actual_hash: verified_dst_hash.to_string(),
                reason: "source and destination resolve to the same physical file (refusing source removal)".into(),
            };
        }
    }
    match std::fs::metadata(src_abs) {
        Ok(m) if m.is_file() => {}
        Ok(_) => {
            return SourcePreDeleteCheck::Error(format!(
                "source path is no longer a regular file before deletion: {}",
                src_abs.display()
            ));
        }
        Err(err) => {
            return SourcePreDeleteCheck::Error(format!(
                "failed to stat source before deletion {}: {err}",
                src_abs.display()
            ));
        }
    }
    let hashed = match wing_photovault_core::hashing::hash_file(src_abs, algo, false) {
        Ok(h) => h,
        Err(err) => {
            return SourcePreDeleteCheck::Error(format!(
                "failed to re-hash source before deletion {}: {err}",
                src_abs.display()
            ));
        }
    };
    if !hashed.hash_hex.eq_ignore_ascii_case(verified_dst_hash) {
        return SourcePreDeleteCheck::Modified {
            actual_hash: hashed.hash_hex.clone(),
            reason: format!(
                "source file changed after copy/verification (verified {}, current {}); keeping source (Fail Closed)",
                &verified_dst_hash[..verified_dst_hash.len().min(12)],
                &hashed.hash_hex[..hashed.hash_hex.len().min(12)]
            ),
        };
    }
    SourcePreDeleteCheck::Match
}

pub(crate) fn print_move_report(report: &MoveReport, format: OutputFormat) -> Result<()> {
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
                "{prefix}{} [{}] -> [{}] {}",
                ui::header("Move"),
                ui::path(&report.from_storage_id),
                ui::path(&report.to_storage_id),
                ui::dim(&format!("({:.2}s)", report.elapsed_ms as f64 / 1000.0))
            ))?;
            pager.line(ui::dim(&format!(
                "  folders={}  actionable={} ({})  moved={} ({})",
                report.selected_folders.len(),
                report.actionable_files,
                human_bytes(report.actionable_bytes),
                report.moved,
                human_bytes(report.moved_bytes),
            )))?;
            pager.line(ui::dim(&format!(
                "  skipped_unbacked={}  skipped_pinned={}  conflicts={}  errors={}",
                report.skipped_unbacked,
                report.skipped_pinned,
                report.conflicts,
                report.errors
            )))?;
            for f in &report.selected_folders {
                if !pager.line(format!(
                    "  * {}  {}",
                    ui::path(&format!("{:<28}", f.folder)),
                    ui::dim(&format!("{:>6} files  {:>10}", f.files, human_bytes(f.bytes)))
                ))? {
                    return Ok(());
                }
            }
            if report.skipped_unbacked > 0 {
                pager.line(ui::warn(&format!(
                    "  (note: {} unbacked file(s) protected; run `wingpv backup` first or pass `--allow-unbacked`)",
                    report.skipped_unbacked
                )))?;
            }
            if report.skipped_pinned > 0 {
                pager.line(ui::dim(&format!(
                    "  (note: {} hot-pinned file(s) protected; pass `--include-pinned` to override)",
                    report.skipped_pinned
                )))?;
            }
        }
    }
    Ok(())
}


