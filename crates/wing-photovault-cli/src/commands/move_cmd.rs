mod cascade;
mod dispatch;
pub(crate) mod execute;
pub(crate) mod plan;
pub(crate) mod render;

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result};
use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::model::StorageTier;
use wing_photovault_core::platform::available_disk_bytes;

use crate::cli::OutputFormat;
use crate::common::catalog;
use crate::storage_guard::{
    check_storage_policy, ensure_storage_online, verify_storage_volume, StoragePolicy,
};

use execute::{execute_move_plan, MoveExecOptions};
use plan::{list_move_folders, plan_single_move, MoveSelectionFilter};
use render::{print_move_folders, MoveReport};

#[cfg(test)]
pub(crate) use cascade::cmd_move_cascade;
pub(crate) use dispatch::cmd_move_dispatch;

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

pub(super) fn collect_local_tier_usable_free_map(cfg: &Config) -> HashMap<String, u64> {
    cfg.storages
        .iter()
        .filter(|s| {
            matches!(
                s.tier,
                StorageTier::Hot | StorageTier::Warm | StorageTier::Archive
            ) && s.allows_mutation()
                && !s.sealed
                && s.root.is_dir()
        })
        .map(|s| {
            let avail = available_disk_bytes(&s.root).unwrap_or(0);
            let reserve = s.min_free_gb.unwrap_or(0).saturating_mul(1_000_000_000);
            (s.id.clone(), avail.saturating_sub(reserve))
        })
        .collect()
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

pub(crate) fn cmd_move(
    config_path: &Path,
    opts: MoveOpts<'_>,
    format: OutputFormat,
) -> Result<()> {
    let _ = execute_move_internal(config_path, opts, None, format, true)?;
    Ok(())
}

pub(crate) fn execute_move_internal(
    config_path: &Path,
    opts: MoveOpts<'_>,
    allowed_file_ids: Option<&HashSet<i64>>,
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

    let selection = MoveSelectionFilter {
        path_prefix: opts.path_prefix,
        year: opts.year,
        from_date: opts.from_date,
        to_date: opts.to_date,
        older_than_days: opts.older_than_days,
        free_gb: opts.free_gb,
        allow_unbacked: opts.allow_unbacked,
        include_pinned: opts.include_pinned,
    };

    if opts.list_folders {
        let db = catalog::preview(&cfg)?;
        let folders = list_move_folders(&db, &src_storage.id, &selection)?;
        print_move_folders(&src_storage.id, &folders, format)?;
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
            stopped_by_control: false,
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

    // Fail Closed: validate storage policies & online before planning.
    for (label, st) in [("source", src_storage), ("destination", dst_storage)] {
        check_storage_policy(st, StoragePolicy::TierMove, label)?;
        ensure_storage_online(st, label)?;
    }

    if !selection.has_any_selector() {
        anyhow::bail!(
            "specify at least one selection filter: <storage:path>, --year, --date, --since/--until, --older-than-days, or --free-gb (or use -l to inspect)"
        );
    }
    if let Some(gb) = selection.free_gb {
        if !gb.is_finite() || gb <= 0.0 {
            anyhow::bail!("--free-gb must be a positive number");
        }
    }
    if let Some(0) = opts.workers_override {
        anyhow::bail!("--workers must be >= 1");
    }

    let plan = {
        let db = catalog::preview(&cfg)?;
        for (label, st) in [("source", src_storage), ("destination", dst_storage)] {
            verify_storage_volume(&db, st, label)?;
        }
        plan_single_move(&db, src_storage, dst_id, &selection, allowed_file_ids)?
    };

    execute_move_plan(
        &cfg,
        config_path,
        plan,
        MoveExecOptions {
            workers_override: opts.workers_override,
            yes: opts.yes,
            dry_run: opts.dry_run,
            quiet: opts.quiet,
        },
        format,
        print_report,
    )
}
