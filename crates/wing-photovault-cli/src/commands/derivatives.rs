use crate::cli::*;
use crate::common::*;
use crate::ui;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;
use wing_photovault_core::config::StorageConfig;
use wing_photovault_core::model::{
    BackupMode, StorageTier,
};
use wing_photovault_db::{
    Database, DerivativeConfidence, DerivativeLinkOptions, FindFilter, JournalEntryInput,
    JournalOpType, JournalState,
    UnlinkAffectedFile,
};

#[derive(Debug, Serialize)]
pub(crate) struct DerivativeUnlinkReport {
    pub(crate) dry_run: bool,
    pub(crate) file_id: i64,
    pub(crate) storage_id: String,
    pub(crate) rel_path: String,
    pub(crate) old_asset_id: i64,
    pub(crate) new_asset_id: Option<i64>,
    pub(crate) affected_files: Vec<UnlinkAffectedFile>,
}

pub(crate) fn cmd_derivatives(
    config_path: &Path,
    args: &DerivativesArgs,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let action_count = usize::from(args.list)
        + usize::from(args.candidates)
        + usize::from(args.link)
        + usize::from(args.unlink);
    if action_count > 1 {
        anyhow::bail!(
            "specify at most one of `--list`, `--candidates`, `--link`, or `--unlink`"
        );
    }

    let (resolved_storage, resolved_path) = resolve_storage_and_path_target(
        config_path,
        args.target.as_deref(),
        None,
        None,
    )?;

    if args.unlink {
        return cmd_derivatives_unlink(
            config_path,
            resolved_storage.as_deref(),
            resolved_path.as_deref(),
            args.file_id,
            args.all_copies,
            args.dry_run,
            quiet,
            format,
        );
    }

    if args.candidates || args.link {
        let captured_from = args
            .since
            .clone()
            .or_else(|| args.year.map(|y| format!("{y:04}")))
            .map(|s| normalize_cli_date_from(&s))
            .transpose()?;
        let captured_to = args
            .until
            .clone()
            .or_else(|| args.year.map(|y| format!("{y:04}")))
            .map(|s| normalize_cli_date_to(&s))
            .transpose()?;
        validate_cli_date_range(captured_from.as_deref(), captured_to.as_deref())?;
        return cmd_link_derivatives(
            config_path,
            DerivativeLinkOptions {
                dry_run: args.candidates || args.dry_run,
                storage_id: resolved_storage,
                path_prefix: resolved_path,
                path_contains: args.path_contains.clone(),
                path_regex: args.path_regex.clone(),
                include_jpeg_to_jpeg: !args.raw_only,
                include_video_to_video: !args.raw_only,
                min_confidence: args.min_confidence.into(),
                exact_confidence: args.confidence.map(Into::into),
                evidence_contains: args.evidence.clone(),
                captured_from,
                captured_to,
            },
            args.limit,
            quiet,
            format,
        );
    }

    // Default or `-l/--list`: list currently linked exported derivatives
    let from_date = args
        .since
        .clone()
        .or_else(|| args.year.map(|y| format!("{y:04}")))
        .map(|s| normalize_cli_date_from(&s))
        .transpose()?;
    let to_date = args
        .until
        .clone()
        .or_else(|| args.year.map(|y| format!("{y:04}")))
        .map(|s| normalize_cli_date_to(&s))
        .transpose()?;
    validate_cli_date_range(from_date.as_deref(), to_date.as_deref())?;

    cmd_derivatives_list(
        config_path,
        resolved_storage,
        resolved_path,
        args.path_contains.clone(),
        args.path_regex.clone(),
        from_date,
        to_date,
        args.limit,
        quiet,
        format,
    )
}

#[derive(Debug, Serialize)]
pub(crate) struct LinkedDerivativeFileItem {
    pub(crate) file_id: i64,
    pub(crate) storage_id: String,
    pub(crate) rel_path: String,
    pub(crate) full_path: String,
    pub(crate) format: String,
    pub(crate) byte_size: i64,
    pub(crate) extra_copies: usize,
}

#[derive(Debug, Serialize)]
pub(crate) struct LinkedDerivativeGroup {
    pub(crate) asset_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) captured_at: Option<String>,
    pub(crate) originals: Vec<LinkedDerivativeFileItem>,
    pub(crate) derivatives: Vec<LinkedDerivativeFileItem>,
}

#[derive(Debug, Serialize)]
pub(crate) struct LinkedDerivativesReport {
    pub(crate) total_assets: usize,
    pub(crate) returned_assets: usize,
    pub(crate) groups: Vec<LinkedDerivativeGroup>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn cmd_derivatives_list(
    config_path: &Path,
    storage_id: Option<String>,
    path_prefix: Option<String>,
    path_contains: Option<String>,
    path_regex: Option<String>,
    from_date: Option<String>,
    to_date: Option<String>,
    limit: usize,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }
    let db = Database::open_preview(&cfg.general.db_path)?.with_host(&cfg.host.id);
    let storage_map: std::collections::HashMap<&str, &StorageConfig> = cfg
        .storages
        .iter()
        .map(|s| (s.id.as_str(), s))
        .collect();

    let sp = start_spinner(quiet, "紐付け済み派生物一覧を集計中...");
    let exported_rows = db.find(&FindFilter {
        storage_id,
        path_prefix,
        path_contains,
        path_regex,
        from_date,
        to_date,
        role: Some("exported".to_string()),
        presence: Some("present".to_string()),
        limit: None,
        ..Default::default()
    })?;

    // Preserve newest-first asset order while deduplicating across backup storages
    let mut ordered_assets: Vec<(i64, Option<String>)> = Vec::new();
    let mut seen_assets: std::collections::HashSet<i64> = std::collections::HashSet::new();
    for r in &exported_rows {
        if let Some(aid) = r.asset_id {
            if seen_assets.insert(aid) {
                ordered_assets.push((aid, r.captured_at.clone()));
            }
        }
    }

    let total_assets = ordered_assets.len();
    let show_count = if limit == 0 {
        total_assets
    } else {
        limit.min(total_assets)
    };

    let storage_rank = |sid: &str| -> (u8, i32) {
        match storage_map.get(sid) {
            Some(st) => {
                let is_backup = u8::from(
                    st.tier == StorageTier::Backup || st.backup_mode != BackupMode::None,
                );
                let prio = st.effective_priority();
                (is_backup, -prio)
            }
            None => (2, 0),
        }
    };
    let resolve_full_path = |sid: &str, rel_path: &str| -> String {
        storage_map
            .get(sid)
            .map(|st| {
                st.root
                    .join(rel_path.replace('/', std::path::MAIN_SEPARATOR_STR))
                    .display()
                    .to_string()
            })
            .unwrap_or_else(|| fmt_vault_path(sid, rel_path))
    };

    let collapse_copies = |mut files: Vec<wing_photovault_db::FindRow>| -> Vec<LinkedDerivativeFileItem> {
        files.sort_by(|a, b| {
            storage_rank(&a.storage_id)
                .cmp(&storage_rank(&b.storage_id))
                .then_with(|| a.rel_path.cmp(&b.rel_path))
                .then_with(|| a.file_id.cmp(&b.file_id))
        });
        // Group identical copies across storages (same filename + format + byte_size within the same asset & role)
        // so backup replicas collapse into `[+N copies]`.
        let mut by_key: Vec<(String, Vec<wing_photovault_db::FindRow>)> = Vec::new();
        for f in files {
            let fname = f
                .rel_path
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(&f.rel_path)
                .to_ascii_lowercase();
            let key = format!("{fname}|{}|{}", f.format, f.byte_size);
            if let Some((_, bucket)) = by_key.iter_mut().find(|(k, _)| *k == key) {
                bucket.push(f);
            } else {
                by_key.push((key, vec![f]));
            }
        }
        by_key
            .into_iter()
            .map(|(_, bucket)| {
                let extra_copies = bucket.len().saturating_sub(1);
                let rep = &bucket[0];
                LinkedDerivativeFileItem {
                    file_id: rep.file_id,
                    storage_id: rep.storage_id.clone(),
                    rel_path: rep.rel_path.clone(),
                    full_path: resolve_full_path(&rep.storage_id, &rep.rel_path),
                    format: rep.format.clone(),
                    byte_size: rep.byte_size,
                    extra_copies,
                }
            })
            .collect()
    };

    let mut groups: Vec<LinkedDerivativeGroup> = Vec::with_capacity(show_count);
    for (aid, captured_at) in ordered_assets.into_iter().take(show_count) {
        let asset_files = db.find(&FindFilter {
            asset_id: Some(aid),
            presence: Some("present".to_string()),
            limit: None,
            ..Default::default()
        })?;
        let mut orig_rows = Vec::new();
        let mut exp_rows = Vec::new();
        for f in asset_files {
            if f.role.eq_ignore_ascii_case("exported") {
                exp_rows.push(f);
            } else if !f.role.eq_ignore_ascii_case("sidecar") {
                orig_rows.push(f);
            }
        }
        groups.push(LinkedDerivativeGroup {
            asset_id: aid,
            captured_at,
            originals: collapse_copies(orig_rows),
            derivatives: collapse_copies(exp_rows),
        });
    }
    sp.finish_and_clear();

    let report = LinkedDerivativesReport {
        total_assets,
        returned_assets: groups.len(),
        groups,
    };

    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        OutputFormat::Jsonl => {
            for g in &report.groups {
                println!("{}", serde_json::to_string(g)?);
            }
        }
        OutputFormat::Text => {
            let mut pager = ui::Pager::new();
            if report.groups.is_empty() {
                pager.line("No linked derivative files (`role = exported`) found.")?;
                pager.line(ui::dim("Tip: Run `wingpv derivatives --candidates` to preview linkable JPEG/DNG/Video derivatives."))?;
            } else {
                pager.line(format!(
                    "{}: {} assets (showing {})",
                    ui::header("Linked Derivatives"),
                    ui::accent(&report.total_assets.to_string()),
                    report.returned_assets
                ))?;
                for (idx, g) in report.groups.iter().enumerate() {
                    if !pager.blank()? {
                        return Ok(());
                    }
                    if !pager.line(format!(
                        "{} asset {} {}",
                        ui::accent(&format!("[{}]", idx + 1)),
                        ui::accent(&format!("#{}", g.asset_id)),
                        ui::dim(&format!("({})", g.captured_at.as_deref().unwrap_or("-")))
                    ))? {
                        return Ok(());
                    }
                    if g.originals.is_empty() {
                        if !pager.line(format!(
                            "  - {} {}",
                            ui::badge("original"),
                            ui::dim("(no present original file found)")
                        ))? {
                            return Ok(());
                        }
                    } else {
                        for o in &g.originals {
                            let copies = if o.extra_copies > 0 {
                                format!("  [+{} copies]", o.extra_copies)
                            } else {
                                String::new()
                            };
                            if !pager.line(format!(
                                "  - {} {} {}",
                                ui::badge("original"),
                                ui::path(&fmt_vault_path(&o.storage_id, &o.rel_path)),
                                ui::dim(&format!(
                                    "({}){}",
                                    human_bytes(o.byte_size.max(0) as u64),
                                    copies
                                ))
                            ))? {
                                return Ok(());
                            }
                        }
                    }
                    for d in &g.derivatives {
                        let copies = if d.extra_copies > 0 {
                            format!("  [+{} copies]", d.extra_copies)
                        } else {
                            String::new()
                        };
                        if !pager.line(format!(
                            "  - {} {} {}",
                            ui::badge("exported"),
                            ui::path(&fmt_vault_path(&d.storage_id, &d.rel_path)),
                            ui::dim(&format!(
                                "({}, file #{}){}",
                                human_bytes(d.byte_size.max(0) as u64),
                                d.file_id,
                                copies
                            ))
                        ))? {
                            return Ok(());
                        }
                    }
                }
                pager.line(ui::dim(
                    "\nTip: Use `wingpv derivatives <storage>:/<rel_path> --unlink -n` (or `--file-id <ID>`) to unlink a mis-linked derivative.",
                ))?;
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn cmd_derivatives_unlink(
    config_path: &Path,
    storage_id: Option<&str>,
    rel_path: Option<&str>,
    file_id: Option<i64>,
    all_copies: bool,
    dry_run: bool,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }
    let mut db = if dry_run {
        Database::open_preview(&cfg.general.db_path)?.with_host(&cfg.host.id)
    } else {
        Database::open(&cfg.general.db_path)?.with_host(&cfg.host.id)
    };

    let (target_file_id, st_id, rel, old_asset_id) = if let Some(fid) = file_id {
        let row = db
            .find(&FindFilter {
                role: Some("exported".to_string()),
                presence: Some("present".to_string()),
                limit: None,
                ..Default::default()
            })?
            .into_iter()
            .find(|r| r.file_id == fid)
            .with_context(|| {
                format!(
                    "present exported derivative file #{fid} not found (only `role = 'exported'` present files can be unlinked)"
                )
            })?;
        (
            row.file_id,
            row.storage_id,
            row.rel_path,
            row.asset_id
                .with_context(|| format!("file #{} has no parent asset_id", row.file_id))?,
        )
    } else {
        let st = storage_id.context(
            "`derivatives --unlink` requires `<storage>:<rel_path>` or `--file-id <ID>`",
        )?;
        let rp = rel_path.context(
            "`derivatives --unlink` requires `<storage>:/<rel_path>` or `--file-id <ID>`",
        )?;
        let detail = db
            .get_file_conflict_detail(st, rp)?
            .with_context(|| format!("file '{}' not found in catalog", fmt_vault_path(st, rp)))?;
        if detail.presence != "present" {
            anyhow::bail!(
                "file '{}' is not present (presence={})",
                fmt_vault_path(st, rp),
                detail.presence
            );
        }
        if detail.role != "exported" {
            anyhow::bail!(
                "file '{}' is not a linked derivative (role={}); only `role = 'exported'` files can be unlinked",
                fmt_vault_path(st, rp),
                detail.role
            );
        }
        let aid = detail
            .asset_id
            .with_context(|| format!("file '{}' has no parent asset_id", fmt_vault_path(st, rp)))?;
        (detail.file_id, detail.storage_id, detail.rel_path, aid)
    };

    let report = if dry_run {
        let plan = db.plan_unlink_derivative(target_file_id, all_copies)?;
        let _ = (st_id, rel, old_asset_id);
        DerivativeUnlinkReport {
            dry_run: true,
            file_id: plan.file_id,
            storage_id: plan.storage_id,
            rel_path: plan.rel_path,
            old_asset_id: plan.old_asset_id,
            new_asset_id: None,
            affected_files: plan.affected_files,
        }
    } else {
        let res = db.unlink_derivative_file_with_scope(target_file_id, all_copies)?;
        let op_group_id = format!("unlink-derivative-{}", chrono::Utc::now().timestamp_millis());
        let jid = db.insert_journal_entry(&JournalEntryInput {
            op_group_id,
            op_type: JournalOpType::UnlinkDerivative,
            state: JournalState::Committed,
            host_id: Some(cfg.host.id.clone()),
            asset_id: Some(res.new_asset_id),
            file_id: Some(res.file_id),
            src_storage_id: Some(res.storage_id.clone()),
            src_rel_path: Some(res.rel_path.clone()),
            dst_storage_id: None,
            dst_rel_path: None,
            expected_algo: None,
            expected_hash: None,
            actual_hash: None,
            byte_size: None,
            error_message: Some(format!(
                "unlinked {} copy(ies) for file #{} from asset #{} -> new asset #{}",
                res.affected_files.len(),
                res.file_id,
                res.old_asset_id,
                res.new_asset_id
            )),
        })?;
        let _ = jid;
        refresh_summaries_with_spinner(&db, quiet);
        DerivativeUnlinkReport {
            dry_run: false,
            file_id: res.file_id,
            storage_id: res.storage_id,
            rel_path: res.rel_path,
            old_asset_id: res.old_asset_id,
            new_asset_id: Some(res.new_asset_id),
            affected_files: res.affected_files,
        }
    };

    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        OutputFormat::Jsonl => println!("{}", serde_json::to_string(&report)?),
        OutputFormat::Text => {
            if report.dry_run {
                println!(
                    "[dry-run] Would unlink {} copy(ies) for derivative file #{} ({}) from asset #{} into a new independent original Asset (DB-only).",
                    report.affected_files.len(),
                    report.file_id,
                    fmt_vault_path(&report.storage_id, &report.rel_path),
                    report.old_asset_id
                );
            } else {
                println!(
                    "Unlinked {} copy(ies) for derivative file #{} ({}) from asset #{} -> new independent Asset #{} (DB-only).",
                    report.affected_files.len(),
                    report.file_id,
                    fmt_vault_path(&report.storage_id, &report.rel_path),
                    report.old_asset_id,
                    report.new_asset_id.unwrap_or_default()
                );
            }
            if report.affected_files.len() > 1 {
                for af in &report.affected_files {
                    println!(
                        "  - #{} {} (role={}, presence={})",
                        af.file_id,
                        fmt_vault_path(&af.storage_id, &af.rel_path),
                        af.role,
                        af.presence
                    );
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn cmd_link_derivatives(
    config_path: &Path,
    opts: DerivativeLinkOptions,
    limit: usize,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let report = if opts.dry_run {
        let db = Database::open_preview(&cfg.general.db_path)?.with_host(&cfg.host.id);
        let sp = start_spinner(quiet, "派生ファイル（JPEG / Enhanced DNG / Video）の一致候補を解析中...");
        let res = db.plan_derivative_jpegs(&opts);
        sp.finish_and_clear();
        res?
    } else {
        let mut db = Database::open(&cfg.general.db_path)?.with_host(&cfg.host.id);
        let sp = start_spinner(quiet, "派生ファイル（JPEG / Enhanced DNG / Video）の紐付けを解析・適用中...");
        let res = db.link_derivative_jpegs(&opts);
        sp.finish_and_clear();
        let rep = res?;
        if !rep.matches.is_empty() {
            refresh_summaries_with_spinner(&db, quiet);
        }
        rep
    };

    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        OutputFormat::Jsonl => {
            for m in &report.matches {
                println!("{}", serde_json::to_string(m)?);
            }
        }
        OutputFormat::Text => {
            let prefix = if report.dry_run { "[dry-run] " } else { "" };
            let verb = if report.dry_run {
                "would link"
            } else {
                "linked"
            };
            let conf_filtered_note = if report.filtered_by_confidence > 0 {
                format!("  filtered_by_confidence={}", report.filtered_by_confidence)
            } else {
                String::new()
            };
            let ev_filtered_note = if report.filtered_by_evidence > 0 {
                format!("  filtered_by_evidence={}", report.filtered_by_evidence)
            } else {
                String::new()
            };
            println!(
                "{prefix}Derivative linking (JPEG/DNG/Video): scanned_candidates={} (video={})  {verb}={} assets ({} files){}{}  ambiguous_skipped={}",
                report.scanned_jpeg_assets + report.scanned_video_assets,
                report.scanned_video_assets,
                report.linked_assets,
                report.linked_files,
                conf_filtered_note,
                ev_filtered_note,
                report.ambiguous_skipped
            );
            if !report.by_confidence.is_empty() {
                println!("\nBy Confidence:");
                for (key, desc) in [
                    ("high", "WPV ID / serial / ts+subsec+model+stem"),
                    ("medium", "ts+model / ts+subsec+stem (no-serial)"),
                    ("low", "EXIF stripped: ts+stem / ts+unique only (review recommended)"),
                ] {
                    if let Some(cnt) = report.by_confidence.get(key) {
                        println!("  - {:<6} {:>8}  ({})", key, cnt, desc);
                    }
                }
                if report.dry_run
                    && opts.exact_confidence.is_none()
                    && (report.by_confidence.contains_key("medium")
                        || report.by_confidence.contains_key("low"))
                {
                    println!(
                        "  Tip: `--min-confidence high` で確証・高のみ一括適用、`--confidence low` で要確認分のみ抽出できます。"
                    );
                }
            }
            if !report.by_evidence.is_empty() {
                println!("\nBy Evidence:");
                let mut ev_rows: Vec<(&String, &u64)> = report.by_evidence.iter().collect();
                let tier_rank = |k: &str| -> u8 {
                    if k.starts_with("[HIGH]") {
                        0
                    } else if k.starts_with("[MED]") {
                        1
                    } else {
                        2
                    }
                };
                ev_rows.sort_by(|(ka, ca), (kb, cb)| {
                    tier_rank(ka)
                        .cmp(&tier_rank(kb))
                        .then_with(|| cb.cmp(ca))
                        .then_with(|| ka.cmp(kb))
                });
                for (ev, cnt) in ev_rows {
                    println!("  - {:<48} {:>8}", ev, cnt);
                }
            }
            if !report.matches.is_empty() {
                let show_n = if limit == 0 {
                    report.matches.len()
                } else {
                    limit.min(report.matches.len())
                };
                // When truncating across multiple tiers, prioritize showing low/medium samples
                // alongside high samples so lower-confidence matches are never hidden.
                let mut sample_rows: Vec<&wing_photovault_db::DerivativeMatchRow> =
                    Vec::with_capacity(show_n);
                if show_n >= report.matches.len() {
                    sample_rows.extend(report.matches.iter());
                } else {
                    let lows: Vec<_> = report
                        .matches
                        .iter()
                        .filter(|m| m.confidence == DerivativeConfidence::Low)
                        .collect();
                    let meds: Vec<_> = report
                        .matches
                        .iter()
                        .filter(|m| m.confidence == DerivativeConfidence::Medium)
                        .collect();
                    let highs: Vec<_> = report
                        .matches
                        .iter()
                        .filter(|m| m.confidence == DerivativeConfidence::High)
                        .collect();
                    let non_empty_tiers = usize::from(!lows.is_empty())
                        + usize::from(!meds.is_empty())
                        + usize::from(!highs.is_empty());
                    if non_empty_tiers <= 1 {
                        sample_rows.extend(report.matches.iter().take(show_n));
                    } else {
                        let base = (show_n / non_empty_tiers).max(1);
                        let mut take_low = lows.len().min(base);
                        let mut take_med = meds.len().min(base);
                        let mut take_high = highs.len().min(base);
                        let mut rem = show_n.saturating_sub(take_low + take_med + take_high);
                        for (avail, taken) in [
                            (lows.len(), &mut take_low),
                            (meds.len(), &mut take_med),
                            (highs.len(), &mut take_high),
                        ] {
                            let add = (avail - *taken).min(rem);
                            *taken += add;
                            rem -= add;
                        }
                        sample_rows.extend(lows.into_iter().take(take_low));
                        sample_rows.extend(meds.into_iter().take(take_med));
                        sample_rows.extend(highs.into_iter().take(take_high));
                    }
                }
                println!(
                    "\nMatched Derivatives (showing {} of {}):",
                    sample_rows.len(),
                    report.matches.len()
                );
                for m in sample_rows {
                    let ts_display = if m.captured_at.is_empty() {
                        "-"
                    } else {
                        m.captured_at.as_str()
                    };
                    println!(
                        "  - [{} | {}] (asset #{}, {})",
                        m.confidence.short_label().trim(),
                        m.evidence,
                        m.target_asset_id,
                        ts_display
                    );
                    println!("      from: {}", m.derivative_path);
                    println!("        ->: {}", m.target_path);
                }
            }
            if !report.ambiguous_samples.is_empty() {
                println!(
                    "\nAmbiguous Skipped (Fail Closed, showing {} of {}):",
                    report.ambiguous_samples.len(),
                    report.ambiguous_skipped
                );
                for a in &report.ambiguous_samples {
                    let ts_display = if a.captured_at.is_empty() {
                        "-"
                    } else {
                        a.captured_at.as_str()
                    };
                    println!("  - {} ({})", a.derivative_path, ts_display);
                    println!("      candidates:");
                    for cand in &a.candidate_paths {
                        println!("        - {cand}");
                    }
                }
            }
        }
    }
    Ok(())
}


