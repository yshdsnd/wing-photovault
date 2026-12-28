use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result};
use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::model::StorageTier;
use wing_photovault_core::platform::available_disk_bytes;

use crate::cli::{MoveArgs, OutputFormat};
use crate::common::{
    catalog, parse_size_bytes, resolve_cli_date_range, resolve_storage_and_path_target,
};

use super::cascade::cmd_move_cascade;
use super::render::{
    render_empty_multi_move_report, render_multi_move_report, render_tier_list_report, MoveReport,
    TierListReport, TierListStorageSummary, TierListTierSummary,
};
use super::{
    cmd_move, collect_local_tier_usable_free_map, demote_target_tier, execute_move_internal,
    parse_tier_keyword, select_writable_storages_for_tier, tier_sort_rank, MoveOpts,
};

struct PlannedMoveBatch {
    from_storage_id: String,
    to_storage_id: String,
    path_prefix: Option<String>,
    allowed_file_ids: Option<HashSet<i64>>,
}

fn handle_list_folders(
    config_path: &Path,
    cfg: &Config,
    args: &MoveArgs,
    from_date: Option<&str>,
    to_date: Option<&str>,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let src_tier_opt = args.src_target.as_deref().and_then(|raw| {
        if cfg.storages.iter().any(|s| s.id == raw) {
            None
        } else {
            parse_tier_keyword(raw)
        }
    });
    if args.src_target.is_none() || src_tier_opt.is_some() {
        let db = catalog::preview(cfg)?;
        let mut target_storages: Vec<&StorageConfig> = cfg
            .storages
            .iter()
            .filter(|s| {
                matches!(
                    s.tier,
                    StorageTier::Hot | StorageTier::Warm | StorageTier::Archive
                ) && src_tier_opt.map(|t| s.tier == t).unwrap_or(true)
            })
            .collect();
        target_storages.sort_by(|a, b| {
            tier_sort_rank(a.tier)
                .cmp(&tier_sort_rank(b.tier))
                .then_with(|| b.effective_priority().cmp(&a.effective_priority()))
                .then_with(|| a.id.cmp(&b.id))
        });

        let mut storage_rows = Vec::new();
        let mut tier_totals: BTreeMap<u8, (String, usize, u64, u64)> = BTreeMap::new();

        for st in target_storages {
            let cands = db.select_move_candidates_range(
                &st.id,
                None,
                args.year.as_deref(),
                from_date,
                to_date,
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
        return render_tier_list_report(&report, format);
    }

    // Single storage list
    let (resolved_from, resolved_prefix) =
        resolve_storage_and_path_target(config_path, args.src_target.as_deref(), None, None)?;
    let from_storage_id = resolved_from.context(
        "move requires a source storage or tier (or omit with `-l` for cross-tier summary)",
    )?;
    cmd_move(
        config_path,
        MoveOpts {
            from_storage_id: &from_storage_id,
            to_storage_id: None,
            list_folders: true,
            path_prefix: resolved_prefix.as_deref(),
            year: args.year.as_deref(),
            from_date,
            to_date,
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
    )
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

    let (from_date, to_date) = resolve_cli_date_range(
        args.date.as_deref(),
        args.since.as_deref(),
        args.until.as_deref(),
    )?;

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
        && (args.cascade
            || (free_target_bytes.is_some() && raw_dst.is_none() && args.demote.is_none()))
    {
        let target_bytes = free_target_bytes.ok_or_else(|| {
            anyhow::anyhow!(
                "--cascade requires `--free <SIZE>` (e.g. `--free 1TB`) or `--free-gb <GB>`"
            )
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
        return handle_list_folders(
            config_path,
            &cfg,
            args,
            from_date.as_deref(),
            to_date.as_deref(),
            quiet,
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
            let from_id = resolved_from
                .with_context(|| format!("could not resolve source storage from '{raw_src}'"))?;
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
            if !matches!(
                st.tier,
                StorageTier::Hot | StorageTier::Warm | StorageTier::Archive
            ) || !st.allows_mutation()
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
    let mut planned_batches: Vec<PlannedMoveBatch> = Vec::new();
    let mut seen_file_ids: HashSet<i64> = HashSet::new();
    let mut tier_free_sim = collect_local_tier_usable_free_map(&cfg);

    {
        let db_ro = catalog::preview(&cfg)?;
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
            let mut batch_ids: HashSet<i64> = HashSet::new();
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
                let dst_cands =
                    select_writable_storages_for_tier(&cfg, dst_tier, Some(&src_st.id));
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
        return render_empty_multi_move_report(args.dry_run, format);
    }

    if !args.dry_run
        && planned_batches.len() > 1
        && crate::common::job_session::has_adopted_job()
    {
        crate::common::job_session::reject_adopted_job(
            &cfg,
            "queued worker adoption does not support multi-batch move; specify a single source and destination storage",
            "UNSUPPORTED_MULTI_SESSION",
        )?;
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
        let stopped = report.stopped_by_control;
        if aggregate_json {
            collected_reports.push(report);
        }
        if stopped {
            break;
        }
    }

    if aggregate_json {
        render_multi_move_report(args.dry_run, collected_reports)?;
    }
    Ok(())
}
