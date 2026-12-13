mod execute;
mod plan;
mod render;

#[allow(unused_imports)]
pub(crate) use execute::{
    evict_backed_archive_folder, execute_move_plan, verify_source_before_delete, MoveExecOptions,
    SourcePreDeleteCheck,
};
#[allow(unused_imports)]
pub(crate) use plan::{
    evaluate_cascade_authorization, list_move_folders, plan_cascade_move, plan_from_cascade_step,
    plan_single_move, CascadeArchiveEviction, CascadeAuthDecision, CascadeMovePlan,
    CascadeMoveStep, CascadeSourceFilter, CascadeSpaceDelta, MoveSelectionFilter,
};
#[allow(unused_imports)]
pub(crate) use render::{
    print_move_folders, print_move_report, MoveItemResult, MoveReport, TierListReport,
    TierListStorageSummary, TierListTierSummary,
};

use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result};
use serde::Serialize;
use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::model::StorageTier;
use wing_photovault_core::platform::available_disk_bytes;
use wing_photovault_db::Database;

use crate::cli::*;
use crate::common::*;
use crate::storage_guard::{
    check_storage_policy, ensure_storage_online, verify_storage_volume, StoragePolicy,
};
use crate::ux;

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


    // Step 1..N: Execute move steps strictly downstream -> upstream directly from each
    // step's snapshotted ile_ids via the shared execute_move_plan executor (never
    // re-evaluating date/year/older-than-days/free-gb selectors).
    for st in &plan.steps {
        let src_st = cfg
            .storages
            .iter()
            .find(|s| s.id == st.from_storage_id)
            .with_context(|| format!("source storage '{}' not found", st.from_storage_id))?;
        let step_plan = {
            let db_ro = Database::open_read_only(&cfg.general.db_path)?;
            plan_from_cascade_step(&db_ro, src_st, st, args.allow_unbacked, args.include_pinned)?
        };
        let _ = execute_move_plan(
            cfg,
            config_path,
            step_plan,
            MoveExecOptions {
                workers_override: args.workers,
                yes: true,
                dry_run: false,
                quiet,
            },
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
        let db = Database::open_read_only(&cfg.general.db_path)?;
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
        let db = Database::open_read_only(&cfg.general.db_path)?;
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
