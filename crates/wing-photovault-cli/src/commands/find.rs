use crate::cli::*;
use crate::common::*;
use crate::format_resolution;
use crate::ui;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::Serialize;
use wing_photovault_core::config::Config;
use wing_photovault_core::copy::{
    safe_join_rel_path, verified_copy_file, CopyStatus,
    VerifiedCopyResult,
};
use wing_photovault_core::diagnose::{
    diagnose_file_on_disk, FileDiagnosticReport, FileHealthVerdict,
};
use wing_photovault_core::metadata::resolve_focal_length_35mm;
use wing_photovault_core::model::HashAlgorithm;
use wing_photovault_db::{
    Database, FindCursor, FindFilter,
};

pub(crate) struct FindExecOpts {
    pub(crate) page_info: bool,
    pub(crate) details: bool,
    pub(crate) diagnose: bool,
    pub(crate) full_path: bool,
    pub(crate) quiet: bool,
    pub(crate) copy_to: Option<PathBuf>,
    pub(crate) with_companions: bool,
    pub(crate) flat: bool,
    pub(crate) unique_names: bool,
    pub(crate) name_prefix: Option<String>,
    pub(crate) dry_run: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct FindDetailItem {
    #[serde(flatten)]
    pub(crate) file: wing_photovault_db::FindRow,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) detail: Option<wing_photovault_db::FileDetailRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) diagnosis: Option<FileDiagnosticReport>,
}

pub(crate) fn cmd_find(
    config_path: &Path,
    filter: FindFilter,
    exec_opts: FindExecOpts,
    format: OutputFormat,
) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }
    if exec_opts.copy_to.is_some()
        && !matches!(
            filter.presence.as_deref().map(|s| s.to_ascii_lowercase()).as_deref(),
            None | Some("present")
        )
    {
        anyhow::bail!(
            "--copy-to requires --presence present (cannot copy missing/corrupted records)"
        );
    }
    let db = Database::open_read_only(&cfg.general.db_path)?;
    let storage_roots: std::collections::HashMap<&str, &Path> = cfg
        .storages
        .iter()
        .map(|s| (s.id.as_str(), s.root.as_path()))
        .collect();

    let enrich_rows = |items: &mut [wing_photovault_db::FindRow]| {
        for row in items {
            if let Some(root) = storage_roots.get(row.storage_id.as_str()) {
                let mut full = root.to_path_buf();
                for seg in row.rel_path.split('/').filter(|s| !s.is_empty()) {
                    full.push(seg);
                }
                row.full_path = Some(full.to_string_lossy().into_owned());
            }
            if let Some(fl) = row.focal_length_mm {
                if let Some(res) = resolve_focal_length_35mm(
                    fl,
                    row.focal_length_35mm,
                    row.camera_model.as_deref(),
                    &cfg.stats.camera_crop_factors,
                ) {
                    row.focal_length_35mm = Some((res.focal_35mm * 10.0).round() / 10.0);
                }
            }
        }
    };

    let mut filter = filter;
    let mut page = db.find_page(&filter)?;
    enrich_rows(&mut page.items);

    if let Some(dest_dir) = exec_opts.copy_to.as_deref() {
        return run_verified_copy_to(
            &cfg,
            &db,
            &page.items,
            dest_dir,
            exec_opts.with_companions,
            exec_opts.flat,
            exec_opts.unique_names,
            exec_opts.name_prefix.as_deref(),
            exec_opts.dry_run,
            format,
        );
    }

    let mut pager = ui::Pager::new();
    let mut shown_total = 0usize;

    loop {
        if exec_opts.details || exec_opts.diagnose {
            let file_ids: Vec<i64> = page.items.iter().map(|r| r.file_id).collect();
            let detail_map = db.get_file_details_batch(&file_ids)?;
            let sp = if exec_opts.diagnose {
                Some(start_spinner(
                    exec_opts.quiet || !matches!(format, OutputFormat::Text),
                    &format!("ヒットした {} 件の実ファイルを診断中...", page.items.len()),
                ))
            } else {
                None
            };

            let mut detailed_items: Vec<FindDetailItem> = Vec::with_capacity(page.items.len());
            for row in page.items {
                let detail = detail_map.get(&row.file_id).cloned();
                let diagnosis = if exec_opts.diagnose {
                    let st_root = storage_roots.get(row.storage_id.as_str()).copied();
                    match st_root {
                        None => Some(FileDiagnosticReport {
                            verdict: FileHealthVerdict::Offline,
                            exists: false,
                            disk_bytes: None,
                            size_matches: None,
                            hash_matches: None,
                            actual_hash: None,
                            format_ok: None,
                            exif_ok: None,
                            zero_filled_head: false,
                            zero_filled_tail: false,
                            issues: vec![format!("storage '{}' is not configured", row.storage_id)],
                        }),
                        Some(root) if !root.is_dir() => Some(FileDiagnosticReport {
                            verdict: FileHealthVerdict::Offline,
                            exists: false,
                            disk_bytes: None,
                            size_matches: None,
                            hash_matches: None,
                            actual_hash: None,
                            format_ok: None,
                            exif_ok: None,
                            zero_filled_head: false,
                            zero_filled_tail: false,
                            issues: vec![format!(
                                "storage '{}' is offline/inaccessible ({})",
                                row.storage_id,
                                root.display()
                            )],
                        }),
                        Some(root) => match safe_join_rel_path(root, &row.rel_path, false) {
                            Ok(abs) => {
                                let exp_hash = detail.as_ref().and_then(|d| {
                                    let hex = d.hash_hex.as_deref()?;
                                    let algo = d
                                        .hash_algo
                                        .as_deref()
                                        .map(parse_hash_algo_str)
                                        .unwrap_or(HashAlgorithm::Blake3);
                                    Some((algo, hex))
                                });
                                Some(diagnose_file_on_disk(
                                    &abs,
                                    Some(row.byte_size.max(0) as u64),
                                    exp_hash,
                                    true,
                                ))
                            }
                            Err(err) => Some(FileDiagnosticReport {
                                verdict: FileHealthVerdict::Unreadable,
                                exists: false,
                                disk_bytes: None,
                                size_matches: None,
                                hash_matches: None,
                                actual_hash: None,
                                format_ok: None,
                                exif_ok: None,
                                zero_filled_head: false,
                                zero_filled_tail: false,
                                issues: vec![err],
                            }),
                        },
                    }
                } else {
                    None
                };
                detailed_items.push(FindDetailItem {
                    file: row,
                    detail,
                    diagnosis,
                });
            }
            if let Some(s) = sp {
                s.finish_and_clear();
            }

            match format {
                OutputFormat::Json => {
                    if exec_opts.page_info {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "items": detailed_items,
                                "has_more": page.has_more,
                                "next_cursor": page.next_cursor,
                            }))?
                        );
                    } else {
                        println!("{}", serde_json::to_string_pretty(&detailed_items)?);
                    }
                    return Ok(());
                }
                OutputFormat::Jsonl => {
                    for item in &detailed_items {
                        println!("{}", serde_json::to_string(item)?);
                    }
                    if let Some(next) = &page.next_cursor {
                        eprintln!("next_cursor={next}");
                    }
                    return Ok(());
                }
                OutputFormat::Text => {
                    if detailed_items.is_empty() && shown_total == 0 {
                        pager.line("No matching files.")?;
                    }
                    for item in &detailed_items {
                        let r = &item.file;
                        let vault_path = fmt_vault_path(&r.storage_id, &r.rel_path);
                        let health_badge = item
                            .diagnosis
                            .as_ref()
                            .map(|d| format!("{} ", ui::badge(d.verdict.as_badge())))
                            .unwrap_or_default();
                        let asset_str = r
                            .asset_id
                            .map(|a| a.to_string())
                            .unwrap_or_else(|| "-".to_string());
                        if !pager.line(format!(
                            "{health_badge}{}",
                            ui::path(&vault_path)
                        ))? {
                            return Ok(());
                        }
                        if !pager.line(ui::dim(&format!(
                            "  id       : file_id={}  asset_id={}  role={}  presence={}",
                            r.file_id, asset_str, r.role, r.presence
                        )))? {
                            return Ok(());
                        }
                        if let Some(ref fp) = r.full_path {
                            if !pager.line(ui::dim(&format!("  disk     : {fp}")))? {
                                return Ok(());
                            }
                        }
                        let res_str = item
                            .detail
                            .as_ref()
                            .and_then(|d| format_resolution(d.width, d.height))
                            .unwrap_or_else(|| "-".to_string());
                        if !pager.line(format!(
                            "  size     : {} ({} bytes)  format={}  res={}",
                            human_bytes(r.byte_size.max(0) as u64),
                            r.byte_size,
                            r.format,
                            res_str
                        ))? {
                            return Ok(());
                        }
                        if !pager.line(format!(
                            "  capture  : {}  {}  {}",
                            r.captured_at.as_deref().unwrap_or("-"),
                            r.camera_model.as_deref().unwrap_or("-"),
                            r.lens_model.as_deref().unwrap_or("-"),
                        ))? {
                            return Ok(());
                        }
                        if !pager.line(ui::dim(&format!(
                            "  exposure : focal={}  f={}  ss={}  iso={}",
                            r.focal_length_mm
                                .map(|f| format!("{f:.0}mm"))
                                .unwrap_or_else(|| "-".to_string()),
                            r.f_number
                                .map(|f| format!("f/{f:.1}"))
                                .unwrap_or_else(|| "-".to_string()),
                            r.shutter_speed_str.as_deref().unwrap_or("-"),
                            r.iso
                                .map(|i| i.to_string())
                                .unwrap_or_else(|| "-".to_string()),
                        )))? {
                            return Ok(());
                        }
                        if let Some(d) = &item.detail {
                            let hash_str = match (&d.hash_algo, &d.hash_hex) {
                                (Some(a), Some(h)) => format!("{a}:{h}"),
                                _ => "-".to_string(),
                            };
                            if !pager.line(ui::dim(&format!(
                                "  hash     : {}  verified={}",
                                hash_str,
                                d.last_verified_at.as_deref().unwrap_or("never")
                            )))? {
                                return Ok(());
                            }
                            if !d.copies.is_empty() {
                                if !pager.line(format!("  copies({}):", d.copies.len()))? {
                                    return Ok(());
                                }
                                for c in &d.copies {
                                    if !pager.line(ui::dim(&format!(
                                        "    - {} ({})",
                                        fmt_vault_path(&c.storage_id, &c.rel_path),
                                        c.role
                                    )))? {
                                        return Ok(());
                                    }
                                }
                            }
                        }
                        if let Some(diag) = &item.diagnosis {
                            let fmt_s = diag
                                .format_ok
                                .map(|b| if b { "ok" } else { "NG" })
                                .unwrap_or("-");
                            let exif_s = diag
                                .exif_ok
                                .map(|b| if b { "ok" } else { "NG" })
                                .unwrap_or("-");
                            let hash_s = diag
                                .hash_matches
                                .map(|b| if b { "match" } else { "MISMATCH" })
                                .unwrap_or("-");
                            if !pager.line(format!(
                                "  diagnose : verdict={}  format={}  exif={}  hash={}  zero_head={}  zero_tail={}",
                                diag.verdict.as_badge(),
                                fmt_s,
                                exif_s,
                                hash_s,
                                diag.zero_filled_head,
                                diag.zero_filled_tail
                            ))? {
                                return Ok(());
                            }
                            for issue in &diag.issues {
                                if !pager.line(ui::err(&format!("    ! {issue}")))? {
                                    return Ok(());
                                }
                            }
                        }
                        shown_total += 1;
                    }
                    if page.has_more {
                        if let Some(next) = &page.next_cursor {
                            if pager.is_enabled() {
                                if pager.prompt_next_cursor_page(shown_total)? {
                                    if let Ok(decoded) = FindCursor::decode(next) {
                                        filter.cursor = Some(decoded);
                                        page = db.find_page(&filter)?;
                                        enrich_rows(&mut page.items);
                                        continue;
                                    }
                                }
                            } else {
                                pager.line(ui::dim(&format!(
                                    "... more results available; pass `--cursor {next}`"
                                )))?;
                            }
                        }
                    }
                    return Ok(());
                }
            }
        }

        match format {
            OutputFormat::Json => {
                if exec_opts.page_info {
                    println!("{}", serde_json::to_string_pretty(&page)?);
                } else {
                    println!("{}", serde_json::to_string_pretty(&page.items)?);
                }
                return Ok(());
            }
            OutputFormat::Jsonl => {
                for r in &page.items {
                    println!("{}", serde_json::to_string(r)?);
                }
                if let Some(next) = &page.next_cursor {
                    eprintln!("next_cursor={next}");
                }
                return Ok(());
            }
            OutputFormat::Text => {
                for r in &page.items {
                    let is_video = matches!(
                        r.format.to_ascii_lowercase().as_str(),
                        "mp4" | "mov" | "m4v" | "avi" | "mts" | "m2ts" | "mkv" | "wmv" | "3gp"
                    );
                    let metric = if is_video {
                        if let Some(ms) = r.duration_ms {
                            format!("{:.1}s", ms as f64 / 1000.0)
                        } else {
                            "-".to_string()
                        }
                    } else if let Some(iso) = r.iso {
                        format!("ISO{iso}")
                    } else if let Some(ms) = r.duration_ms {
                        format!("{:.1}s", ms as f64 / 1000.0)
                    } else {
                        "-".to_string()
                    };
                    let role_tag = match r.role.as_str() {
                        "exported" => format!(" {}", ui::badge("exported")),
                        "sidecar" => format!(" {}", ui::badge("sidecar")),
                        _ => String::new(),
                    };
                    let presence_tag = match r.presence.as_str() {
                        "present" => String::new(),
                        "missing" => format!(" {}", ui::badge("missing")),
                        "corrupted" => format!(" {}", ui::badge("corrupted")),
                        _ => String::new(),
                    };
                    let display_path = if exec_opts.full_path {
                        r.full_path
                            .clone()
                            .unwrap_or_else(|| fmt_vault_path(&r.storage_id, &r.rel_path))
                    } else {
                        fmt_vault_path(&r.storage_id, &r.rel_path)
                    };
                    let id_col = ui::accent(&format!("#{:<7}", r.file_id));
                    if !pager.line(format!(
                        "{id_col} {}{}{}",
                        ui::path(&display_path),
                        role_tag,
                        presence_tag
                    ))? {
                        return Ok(());
                    }
                    let meta_line = format!(
                        "         {}  {:<4}  {:>8}  {:<7}  {}",
                        r.captured_at.as_deref().unwrap_or("-"),
                        r.format,
                        human_bytes(r.byte_size.max(0) as u64),
                        metric,
                        r.camera_model.as_deref().unwrap_or("-"),
                    );
                    if !pager.line(ui::dim(&meta_line))? {
                        return Ok(());
                    }
                    shown_total += 1;
                }
                if let Some(next) = &page.next_cursor {
                    if pager.is_enabled() {
                        if pager.prompt_next_cursor_page(shown_total)? {
                            if let Ok(decoded) = FindCursor::decode(next) {
                                filter.cursor = Some(decoded);
                                page = db.find_page(&filter)?;
                                enrich_rows(&mut page.items);
                                continue;
                            }
                        }
                        return Ok(());
                    }
                    eprintln!("Found {} file(s). Next page: --cursor {next}", page.items.len());
                } else {
                    eprintln!("Found {} file(s).", shown_total);
                }
                return Ok(());
            }
        }
    }
}


#[allow(clippy::too_many_arguments)]
pub(crate) fn run_verified_copy_to(
    cfg: &Config,
    db: &Database,
    matched_rows: &[wing_photovault_db::FindRow],
    dest_dir: &Path,
    with_companions: bool,
    flat: bool,
    unique_names: bool,
    name_prefix: Option<&str>,
    dry_run: bool,
    format: OutputFormat,
) -> Result<()> {
    // Preflight destination directory check (Fail Closed in both dry-run and apply):
    // refuse if `dest_dir` or any existing ancestor is a non-directory (e.g. a regular file or symlink).
    let mut probe = Some(dest_dir);
    while let Some(p) = probe {
        match std::fs::symlink_metadata(p) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    anyhow::bail!(
                        "--copy-to destination '{}' is invalid: '{}' already exists as a non-directory or symlink (Fail Closed)",
                        dest_dir.display(),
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
                    "failed to inspect --copy-to destination '{}' (at '{}'): {err}",
                    dest_dir.display(),
                    p.display()
                );
            }
        }
    }

    let resolved_prefix = if unique_names {
        match name_prefix {
            Some(raw) => wing_photovault_core::copy::sanitize_work_copy_prefix(raw)
                .map_err(|msg| anyhow::anyhow!(msg))?,
            None => "WPV".to_string(),
        }
    } else {
        "WPV".to_string()
    };
    let storage_roots: std::collections::HashMap<&str, &Path> = cfg
        .storages
        .iter()
        .map(|s| (s.id.as_str(), s.root.as_path()))
        .collect();

    let candidates = db.resolve_copy_candidates(matched_rows, with_companions)?;

    // Deduplicate by content_id (preferring an existing local/higher-tier copy over an offline/NAS one).
    let mut by_content: std::collections::BTreeMap<i64, Vec<&wing_photovault_db::CopyCandidateRow>> =
        std::collections::BTreeMap::new();
    let mut no_content: Vec<&wing_photovault_db::CopyCandidateRow> = Vec::new();
    for c in &candidates {
        if let Some(cid) = c.content_id {
            by_content.entry(cid).or_default().push(c);
        } else {
            no_content.push(c);
        }
    }

    let mut chosen: Vec<&wing_photovault_db::CopyCandidateRow> = Vec::new();
    for (_cid, group) in by_content {
        // Pick first copy whose source root is configured and file exists on disk; otherwise fallback to first.
        let picked = group
            .iter()
            .copied()
            .find(|c| {
                storage_roots
                    .get(c.storage_id.as_str())
                    .and_then(|root| safe_join_rel_path(root, &c.rel_path, false).ok())
                    .is_some_and(|p| p.is_file())
            })
            .unwrap_or(group[0]);
        chosen.push(picked);
    }
    chosen.extend(no_content);

    let mut planned_dsts: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    let mut items: Vec<VerifiedCopyResult> = Vec::new();

    for c in chosen {
        let effective_rel = if unique_names {
            wing_photovault_core::copy::apply_unique_work_copy_rel_path_with_prefix(
                &c.rel_path,
                c.asset_id,
                c.file_id,
                &resolved_prefix,
            )
        } else {
            c.rel_path.clone()
        };
        let dst = match safe_join_rel_path(dest_dir, &effective_rel, flat) {
            Ok(p) => p,
            Err(err) => {
                items.push(VerifiedCopyResult {
                    src_path: fmt_vault_path(&c.storage_id, &c.rel_path),
                    dst_path: dest_dir.to_string_lossy().into_owned(),
                    byte_size: c.byte_size.max(0) as u64,
                    status: CopyStatus::Failed,
                    hash_hex: None,
                    detail: Some(err),
                });
                continue;
            }
        };

        // Guard against two distinct files mapping to the same destination (e.g. under --flat)
        if !planned_dsts.insert(dst.clone()) {
            items.push(VerifiedCopyResult {
                src_path: format!("{}:{}", c.storage_id, c.rel_path),
                dst_path: dst.to_string_lossy().into_owned(),
                byte_size: c.byte_size.max(0) as u64,
                status: CopyStatus::ConflictDifferentContent,
                hash_hex: None,
                detail: Some(
                    "multiple matched files map to the same destination path (refusing overwrite)"
                        .into(),
                ),
            });
            continue;
        }

        let Some(root) = storage_roots.get(c.storage_id.as_str()) else {
            items.push(VerifiedCopyResult {
                src_path: format!("{}:{}", c.storage_id, c.rel_path),
                dst_path: dst.to_string_lossy().into_owned(),
                byte_size: c.byte_size.max(0) as u64,
                status: CopyStatus::MissingSource,
                hash_hex: None,
                detail: Some(format!(
                    "storage '{}' is not configured with a local/UNC root in config",
                    c.storage_id
                )),
            });
            continue;
        };

        let src = match safe_join_rel_path(root, &c.rel_path, false) {
            Ok(p) => p,
            Err(err) => {
                items.push(VerifiedCopyResult {
                    src_path: fmt_vault_path(&c.storage_id, &c.rel_path),
                    dst_path: dst.to_string_lossy().into_owned(),
                    byte_size: c.byte_size.max(0) as u64,
                    status: CopyStatus::Failed,
                    hash_hex: None,
                    detail: Some(err),
                });
                continue;
            }
        };

        let algo = match c.hash_algo.as_str() {
            "sha256" => HashAlgorithm::Sha256,
            _ => HashAlgorithm::Blake3,
        };
        let res = verified_copy_file(&src, &dst, algo, c.hash_hex.as_deref(), dry_run);
        items.push(res);
    }

    #[derive(Serialize)]
    struct CopyToReport {
        dry_run: bool,
        dest_dir: String,
        with_companions: bool,
        flat: bool,
        planned_files: usize,
        copied: usize,
        would_copy: usize,
        skipped_identical: usize,
        conflicts: usize,
        missing_sources: usize,
        failed: usize,
        bytes_copied_or_planned: u64,
        items: Vec<VerifiedCopyResult>,
    }

    let copied = items
        .iter()
        .filter(|i| i.status == CopyStatus::Copied)
        .count();
    let would_copy = items
        .iter()
        .filter(|i| i.status == CopyStatus::WouldCopy)
        .count();
    let skipped_identical = items
        .iter()
        .filter(|i| i.status == CopyStatus::SkippedIdentical)
        .count();
    let conflicts = items
        .iter()
        .filter(|i| i.status == CopyStatus::ConflictDifferentContent)
        .count();
    let missing_sources = items
        .iter()
        .filter(|i| i.status == CopyStatus::MissingSource)
        .count();
    let failed = items
        .iter()
        .filter(|i| i.status == CopyStatus::Failed)
        .count();
    let bytes_copied_or_planned: u64 = items
        .iter()
        .filter(|i| matches!(i.status, CopyStatus::Copied | CopyStatus::WouldCopy))
        .map(|i| i.byte_size)
        .sum();

    let report = CopyToReport {
        dry_run,
        dest_dir: dest_dir.to_string_lossy().into_owned(),
        with_companions,
        flat,
        planned_files: items.len(),
        copied,
        would_copy,
        skipped_identical,
        conflicts,
        missing_sources,
        failed,
        bytes_copied_or_planned,
        items,
    };

    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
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
                ui::header(&format!("Copy-to {}", report.dest_dir)),
                human_bytes(report.bytes_copied_or_planned)
            ))?;
            pager.line(ui::dim(&format!(
                "  planned={}  copied={}  would_copy={}  skipped={}  conflicts={}  missing={}  failed={}",
                report.planned_files,
                report.copied,
                report.would_copy,
                report.skipped_identical,
                report.conflicts,
                report.missing_sources,
                report.failed,
            )))?;
            for item in &report.items {
                let tag = match item.status {
                    CopyStatus::WouldCopy => "would-copy",
                    CopyStatus::Copied => "copied",
                    CopyStatus::SkippedIdentical => "skipped",
                    CopyStatus::ConflictDifferentContent => "CONFLICT",
                    CopyStatus::MissingSource => "MISSING",
                    CopyStatus::Failed => "FAILED",
                };
                if !pager.line(format!(
                    "  - {} {}",
                    ui::badge_padded(tag, 10),
                    ui::path(&item.src_path)
                ))? {
                    break;
                }
                if !pager.line(ui::dim(&format!("      -> {}", item.dst_path)))? {
                    break;
                }
                if let Some(detail) = &item.detail {
                    if !pager.line(ui::dim(&format!("      — {detail}")))? {
                        break;
                    }
                }
            }
        }
    }

    if !report.dry_run
        && (report.failed > 0 || report.conflicts > 0 || report.missing_sources > 0)
    {
        anyhow::bail!(
            "find --copy-to finished with unresolved issues: conflicts={}, missing={}, failed={} (copied={}; see report above)",
            report.conflicts,
            report.missing_sources,
            report.failed,
            report.copied
        );
    }

    Ok(())
}


