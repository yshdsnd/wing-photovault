use std::path::Path;

use anyhow::{Context, Result};
use wing_photovault_core::config::{Config, StorageConfig};

use crate::cli::{MoveArgs, OutputFormat};
use crate::common::{
    catalog, fmt_vault_path, human_bytes, parse_storage_target, resolve_cli_date_range,
};
use crate::ux;

use super::execute::{evict_backed_archive_folder, execute_move_plan, MoveExecOptions};
use super::plan::{
    evaluate_cascade_authorization, plan_cascade_move, plan_from_cascade_step,
    CascadeAuthDecision, CascadeSourceFilter,
};
use super::render::render_cascade_plan_preview;
use super::{collect_local_tier_usable_free_map, parse_tier_keyword};

pub(crate) fn cmd_move_cascade(
    config_path: &Path,
    cfg: &Config,
    args: &MoveArgs,
    target_free_bytes: u64,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let raw_src = args.src_target.as_deref().ok_or_else(|| {
        anyhow::anyhow!(
            "--cascade requires a source storage (e.g. `wingpv move ssd_hot_i --free 1TB -n`)"
        )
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
                .with_context(|| {
                    format!("source tier '{raw_src}' has no online writable storage")
                })?;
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

    let (from_date, to_date) = resolve_cli_date_range(
        args.date.as_deref(),
        args.since.as_deref(),
        args.until.as_deref(),
    )?;
    let source_filter = CascadeSourceFilter {
        path_prefix: src_path_prefix,
        year: args.year.clone(),
        from_date,
        to_date,
        older_than_days: args.older_than_days,
    };

    let usable_free_map = collect_local_tier_usable_free_map(cfg);

    let plan = {
        let db = catalog::preview(cfg)?;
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

    if render_cascade_plan_preview(&plan, args.dry_run, format)? {
        return Ok(());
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

    if crate::common::job_session::has_adopted_job()
        && (!plan.archive_evictions.is_empty() || plan.steps.len() > 1)
    {
        crate::common::job_session::reject_adopted_job(
            cfg,
            "queued worker adoption does not support multi-step cascade move",
            "UNSUPPORTED_MULTI_SESSION",
        )?;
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
        let ev_outcome = evict_backed_archive_folder(cfg, st, &ev.folder)?;
        if (!ev_outcome.stopped_by_control || ev_outcome.removed > 0)
            && matches!(format, OutputFormat::Text)
        {
            println!(
                "Released backed-up archive folder {} ({} files, {} freed)",
                fmt_vault_path(&ev.storage_id, &ev.folder),
                ev_outcome.removed,
                human_bytes(ev_outcome.freed_bytes)
            );
        }
        if ev_outcome.stopped_by_control {
            return Ok(());
        }
    }

    // Step 1..N: Execute move steps strictly downstream -> upstream directly from each
    // step's snapshotted file_ids via the shared execute_move_plan executor (never
    // re-evaluating date/year/older-than-days/free-gb selectors).
    for st in &plan.steps {
        let src_st = cfg
            .storages
            .iter()
            .find(|s| s.id == st.from_storage_id)
            .with_context(|| format!("source storage '{}' not found", st.from_storage_id))?;
        let step_plan = {
            let db_ro = catalog::preview(cfg)?;
            plan_from_cascade_step(&db_ro, src_st, st, args.allow_unbacked, args.include_pinned)?
        };
        let step_report = execute_move_plan(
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
        if step_report.stopped_by_control {
            break;
        }
    }

    Ok(())
}
