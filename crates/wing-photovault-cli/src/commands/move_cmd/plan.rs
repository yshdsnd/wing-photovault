use std::collections::HashSet;

use anyhow::Result;
use serde::Serialize;
use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::model::StorageTier;
use wing_photovault_db::{Database, MoveCandidateRow, MoveFolderSummary};

use crate::cli::OutputFormat;

use super::{parse_tier_keyword, tier_sort_rank};

/// Pure selection criteria extracted from CLI options for single-step moves.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct MoveSelectionFilter<'a> {
    pub(crate) path_prefix: Option<&'a str>,
    pub(crate) year: Option<&'a str>,
    pub(crate) from_date: Option<&'a str>,
    pub(crate) to_date: Option<&'a str>,
    pub(crate) older_than_days: Option<u64>,
    pub(crate) free_gb: Option<f64>,
    pub(crate) allow_unbacked: bool,
    pub(crate) include_pinned: bool,
}

impl<'a> MoveSelectionFilter<'a> {
    pub(crate) fn has_any_selector(&self) -> bool {
        self.path_prefix.is_some()
            || self.year.is_some()
            || self.from_date.is_some()
            || self.to_date.is_some()
            || self.older_than_days.is_some()
            || self.free_gb.is_some()
    }
}

/// Concrete, snapshotted move execution plan shared by regular moves and cascade steps.
#[derive(Debug, Clone)]
pub(crate) struct MoveExecutionPlan {
    pub(crate) from_storage_id: String,
    pub(crate) to_storage_id: String,
    pub(crate) selected_folders: Vec<MoveFolderSummary>,
    pub(crate) actionable: Vec<MoveCandidateRow>,
    pub(crate) skipped_unbacked: usize,
    pub(crate) skipped_pinned: usize,
}

impl MoveExecutionPlan {
    pub(crate) fn actionable_bytes(&self) -> u64 {
        self.actionable.iter().map(|c| c.byte_size.max(0) as u64).sum()
    }
}

pub(crate) fn list_move_folders(
    db: &Database,
    src_storage_id: &str,
    filter: &MoveSelectionFilter<'_>,
) -> Result<Vec<MoveFolderSummary>> {
    let cands = db.select_move_candidates_range(
        src_storage_id,
        filter.path_prefix,
        filter.year,
        filter.from_date,
        filter.to_date,
    )?;
    Ok(wing_photovault_db::summarize_move_folders(&cands))
}

/// Build a concrete [MoveExecutionPlan] from CLI selection criteria (used by regular move).
pub(crate) fn plan_single_move(
    db: &Database,
    src_storage: &StorageConfig,
    dst_storage_id: &str,
    filter: &MoveSelectionFilter<'_>,
    allowed_file_ids: Option<&HashSet<i64>>,
) -> Result<MoveExecutionPlan> {
    let mut all_cands = db.select_move_candidates_range(
        &src_storage.id,
        filter.path_prefix,
        filter.year,
        filter.from_date,
        filter.to_date,
    )?;
    if let Some(allowed) = allowed_file_ids {
        all_cands.retain(|c| allowed.contains(&c.file_id));
    }
    let cutoff_date = filter.older_than_days.map(|days| {
        (chrono::Utc::now() - chrono::Duration::days(days as i64))
            .format("%Y-%m-%d")
            .to_string()
    });

    let protect_pinned = src_storage.tier == StorageTier::Hot && !filter.include_pinned;
    let mut skipped_unbacked = 0usize;
    let mut skipped_pinned = 0usize;
    let mut eligible: Vec<MoveCandidateRow> = Vec::new();
    for c in all_cands {
        if protect_pinned && c.is_hot_pinned {
            skipped_pinned += 1;
            continue;
        }
        if !filter.allow_unbacked && !c.is_backed_up {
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

    if let Some(gb) = filter.free_gb {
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

    let chosen_folders: HashSet<&str> = folder_summaries
        .iter()
        .map(|f| f.folder.as_str())
        .collect();
    let actionable: Vec<MoveCandidateRow> = eligible
        .into_iter()
        .filter(|c| chosen_folders.contains(c.folder.as_str()))
        .collect();

    Ok(MoveExecutionPlan {
        from_storage_id: src_storage.id.clone(),
        to_storage_id: dst_storage_id.to_string(),
        selected_folders: folder_summaries,
        actionable,
        skipped_unbacked,
        skipped_pinned,
    })
}

/// Build a [MoveExecutionPlan] directly from a pre-planned [CascadeMoveStep]'s
/// snapshotted ile_ids. Does NOT re-evaluate date/year/older-than-days/free-gb selectors,
/// preventing scope widening between planning and execution while still upholding unbacked
/// and hot-pinned safety guards.
pub(crate) fn plan_from_cascade_step(
    db: &Database,
    src_storage: &StorageConfig,
    step: &CascadeMoveStep,
    allow_unbacked: bool,
    include_pinned: bool,
) -> Result<MoveExecutionPlan> {
    let step_ids: HashSet<i64> = step.file_ids.iter().copied().collect();
    let mut all_cands =
        db.select_move_candidates_range(&src_storage.id, Some(step.folder.as_str()), None, None, None)?;
    all_cands.retain(|c| step_ids.contains(&c.file_id));

    let protect_pinned = src_storage.tier == StorageTier::Hot && !include_pinned;
    let mut skipped_unbacked = 0usize;
    let mut skipped_pinned = 0usize;
    let mut actionable: Vec<MoveCandidateRow> = Vec::new();
    for c in all_cands {
        if protect_pinned && c.is_hot_pinned {
            skipped_pinned += 1;
            continue;
        }
        if !allow_unbacked && !c.is_backed_up {
            skipped_unbacked += 1;
            continue;
        }
        actionable.push(c);
    }

    let selected_folders = wing_photovault_db::summarize_move_folders(&actionable);
    Ok(MoveExecutionPlan {
        from_storage_id: step.from_storage_id.clone(),
        to_storage_id: step.to_storage_id.clone(),
        selected_folders,
        actionable,
        skipped_unbacked,
        skipped_pinned,
    })
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use wing_photovault_core::model::{
        AccessMode, BackupMode, ExtractedMetadata, FileRole, HashAlgorithm, MediaKind, MediaType,
        StorageStatus,
    };
    use wing_photovault_db::UpsertFileInput;

    fn mk_storage(id: &str, tier: StorageTier, backup_mode: BackupMode) -> StorageConfig {
        StorageConfig {
            id: id.to_string(),
            root: PathBuf::from(format!("/tmp/{id}")),
            media: MediaType::Ssd,
            tier,
            access_mode: if backup_mode == BackupMode::External {
                AccessMode::ReadOnly
            } else {
                AccessMode::Managed
            },
            backup_mode,
            failure_domain: Some(id.to_string()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        }
    }

    fn mk_file(sid: &str, rel: &str, hash: &str, captured: &str, role: FileRole) -> UpsertFileInput {
        UpsertFileInput {
            storage_id: sid.to_string(),
            rel_path: rel.to_string(),
            file_name: rel.rsplit('/').next().unwrap().to_string(),
            file_stem: rel.rsplit('/').next().unwrap().split('.').next().unwrap().to_string(),
            ext: ".jpg".to_string(),
            byte_size: 2048,
            mtime_ns: 100,
            ctime_ns: None,
            media_kind: MediaKind::Image,
            format: "jpeg".to_string(),
            role,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.to_string(),
            partial_hash: None,
            metadata: Some(ExtractedMetadata {
                    extractor: "fixture".into(),
                captured_at: Some(captured.to_string()),
                ..Default::default()
            }),
        }
    }

    #[test]
    fn plan_single_move_matches_across_repeated_eval_and_cascade_step_never_widens() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("h1", "Host", "windows").unwrap();
        let hot = mk_storage("hot", StorageTier::Hot, BackupMode::None);
        let warm = mk_storage("warm", StorageTier::Warm, BackupMode::None);
        let bak = mk_storage("bak", StorageTier::Backup, BackupMode::External);
        db.upsert_storage(&hot, "h1", StorageStatus::Online).unwrap();
        db.upsert_storage(&warm, "h1", StorageStatus::Online).unwrap();
        db.upsert_storage(&bak, "h1", StorageStatus::Online).unwrap();

        let r_hot = db.start_scan_run("hot", "full").unwrap();
        let r_bak = db.start_scan_run("bak", "full").unwrap();
        db.upsert_scanned_batch(
            &[
                mk_file("hot", "2024/2024_01_01/A.JPG", "h_a", "2024-01-01T10:00:00", FileRole::Original),
                mk_file("hot", "2024/2024_01_01/B.JPG", "h_b", "2024-01-01T10:01:00", FileRole::Original),
            ],
            r_hot,
        )
        .unwrap();
        db.upsert_scanned_batch(
            &[
                mk_file("bak", "2024/2024_01_01/A.JPG", "h_a", "2024-01-01T10:00:00", FileRole::Backup),
                mk_file("bak", "2024/2024_01_01/B.JPG", "h_b", "2024-01-01T10:01:00", FileRole::Backup),
            ],
            r_bak,
        )
        .unwrap();

        let filter = MoveSelectionFilter {
            path_prefix: Some("2024/2024_01_01/A.JPG"),
            ..Default::default()
        };
        let p1 = plan_single_move(&db, &hot, "warm", &filter, None).unwrap();
        let p2 = plan_single_move(&db, &hot, "warm", &filter, None).unwrap();
        let ids1: Vec<i64> = p1.actionable.iter().map(|c| c.file_id).collect();
        let ids2: Vec<i64> = p2.actionable.iter().map(|c| c.file_id).collect();
        assert_eq!(ids1.len(), 1);
        assert_eq!(ids1, ids2);

        // Build a cascade step snapshotted to ONLY A.JPG's file_id inside folder 2024/2024_01_01.
        // Even though B.JPG is in the same folder and C.JPG is added later, plan_from_cascade_step
        // MUST stay strictly bound to the snapshotted file_ids (never widen to B or C).
        let step = CascadeMoveStep {
            stage: "hot->warm".to_string(),
            from_storage_id: "hot".to_string(),
            to_storage_id: "warm".to_string(),
            folder: "2024/2024_01_01".to_string(),
            files: 1,
            bytes: 2048,
            file_ids: ids1.clone(),
        };
        db.upsert_scanned_batch(
            &[mk_file("hot", "2024/2024_01_01/C.JPG", "h_c", "2024-01-01T10:02:00", FileRole::Original)],
            r_hot,
        )
        .unwrap();
        db.upsert_scanned_batch(
            &[mk_file("bak", "2024/2024_01_01/C.JPG", "h_c", "2024-01-01T10:02:00", FileRole::Backup)],
            r_bak,
        )
        .unwrap();

        let step_plan = plan_from_cascade_step(&db, &hot, &step, false, false).unwrap();
        let step_ids: Vec<i64> = step_plan.actionable.iter().map(|c| c.file_id).collect();
        assert_eq!(step_ids, ids1);
    }
}
