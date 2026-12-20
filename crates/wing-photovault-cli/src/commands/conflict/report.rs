use anyhow::Result;
use serde::Serialize;

use super::diagnose::ConflictPairDiagnosis;
use crate::cli::{OutputFormat, ResolveConflictMode};
use crate::common::{fmt_vault_path, human_bytes};
use crate::ui;

#[derive(Debug, Serialize)]
pub(super) struct ConflictListPairSummary {
    pub(super) src_storage_id: String,
    pub(super) dst_storage_id: String,
    pub(super) total_conflicts: usize,
    pub(super) smaller_src_count: usize,
    pub(super) non_smaller_src_count: usize,
}

#[derive(Debug, Serialize)]
pub(super) struct ConflictListFolderSummary {
    pub(super) src_storage_id: String,
    pub(super) dst_storage_id: String,
    pub(super) folder: String,
    pub(super) total_conflicts: usize,
    pub(super) smaller_src_count: usize,
    pub(super) non_smaller_src_count: usize,
}

#[derive(Debug, Serialize)]
pub(super) struct ConflictListItem {
    pub(super) src_storage_id: String,
    pub(super) dst_storage_id: String,
    pub(super) rel_path: String,
    pub(super) src_byte_size: i64,
    pub(super) dst_byte_size: i64,
    pub(super) src_copies: u64,
    pub(super) dst_copies: u64,
    pub(super) src_missing_exif: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) src_resolution: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) dst_resolution: Option<String>,
    pub(super) src_smaller_than_dst: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) diagnosis: Option<ConflictPairDiagnosis>,
}

#[derive(Debug, Serialize)]
pub(super) struct ConflictListReport {
    pub(super) total_conflicts: usize,
    pub(super) smaller_src_count: usize,
    pub(super) non_smaller_src_count: usize,
    pub(super) by_pair: Vec<ConflictListPairSummary>,
    pub(super) by_folder: Vec<ConflictListFolderSummary>,
    pub(super) items: Vec<ConflictListItem>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct ConflictRemoveSrcItem {
    pub(super) src_storage_id: String,
    pub(super) dst_storage_id: String,
    pub(super) rel_path: String,
    pub(super) byte_size: u64,
    pub(super) is_last_copy: bool,
    pub(super) status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) record_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct ConflictRemoveSrcReport {
    pub(super) mode: String,
    pub(super) dry_run: bool,
    pub(super) matched: usize,
    pub(super) succeeded: usize,
    pub(super) would_apply: usize,
    pub(super) last_copy_count: usize,
    pub(super) skipped: usize,
    pub(super) errors: usize,
    pub(super) total_bytes: u64,
    pub(super) items: Vec<ConflictRemoveSrcItem>,
}

#[derive(Debug, Serialize)]
pub(super) struct ResolveConflictReport {
    pub(super) dry_run: bool,
    pub(super) mode: ResolveConflictMode,
    pub(super) src_storage_id: String,
    pub(super) src_rel_path: String,
    pub(super) src_byte_size: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) src_resolution: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) dst_storage_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) dst_rel_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) dst_byte_size: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) dst_resolution: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) quarantine_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) quarantine_record_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) renamed_rel_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) resolved_journal_id: Option<i64>,
}

#[derive(Debug, Serialize)]
pub(super) struct ResolveConflictBatchItem {
    pub(super) rel_path: String,
    pub(super) src_byte_size: i64,
    pub(super) dst_byte_size: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) src_resolution: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) dst_resolution: Option<String>,
    pub(super) status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) detail: Option<String>,
}

#[derive(Debug, Serialize)]
pub(super) struct ResolveConflictBatchReport {
    pub(super) dry_run: bool,
    pub(super) mode: ResolveConflictMode,
    pub(super) src_storage_id: String,
    pub(super) dst_storage_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) path_prefix: Option<String>,
    pub(super) total_conflicts: usize,
    pub(super) eligible: usize,
    pub(super) resolved: usize,
    pub(super) skipped_src_not_smaller: usize,
    pub(super) failed: usize,
    pub(super) quarantine_bytes: u64,
    pub(super) restore_bytes: u64,
    pub(super) items: Vec<ResolveConflictBatchItem>,
}

pub(super) fn print_list(
    report: &ConflictListReport,
    limit: usize,
    format: OutputFormat,
) -> Result<()> {
    match format {
        OutputFormat::Json => crate::common::print_json(report)?,
        OutputFormat::Jsonl => crate::common::print_json_lines(&report.items)?,
        OutputFormat::Text => {
            let mut pager = ui::Pager::new();
            if report.total_conflicts == 0 {
                pager.line("No same-path differing-content conflicts found.")?;
                return Ok(());
            }
            pager.line(format!(
                "{}: total={}  {}",
                ui::header("Same-Path Conflicts"),
                ui::accent(&report.total_conflicts.to_string()),
                ui::dim(&format!(
                    "(src < backup: {}, src >= backup: {})",
                    report.smaller_src_count, report.non_smaller_src_count
                ))
            ))?;
            pager.line(format!("\n{}", ui::section("By Storage Pair:")))?;
            for p in &report.by_pair {
                if !pager.line(format!(
                    "  - {} <- {} : {} conflict(s) {}",
                    ui::path(&p.src_storage_id),
                    ui::path(&p.dst_storage_id),
                    ui::accent(&p.total_conflicts.to_string()),
                    ui::dim(&format!(
                        "(src < backup: {}, src >= backup: {})",
                        p.smaller_src_count, p.non_smaller_src_count
                    ))
                ))? {
                    return Ok(());
                }
            }
            if !report.by_folder.is_empty() {
                pager.line(format!("\n{}", ui::section("By Folder (top 15):")))?;
                let mut sorted_folders: Vec<&ConflictListFolderSummary> =
                    report.by_folder.iter().collect();
                sorted_folders.sort_by(|a, b| {
                    b.total_conflicts
                        .cmp(&a.total_conflicts)
                        .then_with(|| a.folder.cmp(&b.folder))
                });
                for f in sorted_folders.iter().take(15) {
                    if !pager.line(format!(
                        "  - {:>5}  {}",
                        ui::accent(&f.total_conflicts.to_string()),
                        ui::path(&fmt_vault_path(&f.src_storage_id, &f.folder)),
                    ))? {
                        return Ok(());
                    }
                    if !pager.line(ui::dim(&format!(
                        "           backup: {}  (src<bak={}, src>=bak={})",
                        f.dst_storage_id, f.smaller_src_count, f.non_smaller_src_count
                    )))? {
                        return Ok(());
                    }
                }
                if sorted_folders.len() > 15
                    && !pager.line(ui::dim(&format!(
                        "  ... and {} more folder(s)",
                        sorted_folders.len() - 15
                    )))?
                {
                    return Ok(());
                }
            }
            let show_n = if limit == 0 {
                report.items.len()
            } else {
                limit.min(report.items.len())
            };
            if show_n > 0 {
                pager.line(format!(
                    "\n{}",
                    ui::section(&format!(
                        "Sample Conflicts ({show_n} of {}):",
                        report.items.len()
                    ))
                ))?;
                for item in report.items.iter().take(show_n) {
                    let s_res = item.src_resolution.as_deref().unwrap_or("-");
                    let d_res = item.dst_resolution.as_deref().unwrap_or("-");
                    let marker = if let Some(diag) = &item.diagnosis {
                        diag.verdict.as_str()
                    } else if item.src_smaller_than_dst {
                        "src<bak"
                    } else {
                        "src>=bak"
                    };
                    let delta = item.src_byte_size - item.dst_byte_size;
                    let delta_note = if delta == 0 {
                        "same-bytes".to_string()
                    } else if delta > 0 {
                        format!("+{}", human_bytes(delta as u64))
                    } else {
                        format!("-{}", human_bytes(delta.unsigned_abs()))
                    };
                    let exif_tag = if item.src_missing_exif {
                        format!(" {}", ui::badge("src:EXIF欠損"))
                    } else {
                        String::new()
                    };
                    if !pager.line(format!(
                        "  - {} {}{}",
                        ui::badge(marker),
                        ui::path(&fmt_vault_path(&item.src_storage_id, &item.rel_path)),
                        exif_tag
                    ))? {
                        return Ok(());
                    }
                    if !pager.line(ui::dim(&format!(
                        "      src {} ({})  vs  {} {} ({})  [{} | copies {}v{}]",
                        human_bytes(item.src_byte_size.max(0) as u64),
                        s_res,
                        item.dst_storage_id,
                        human_bytes(item.dst_byte_size.max(0) as u64),
                        d_res,
                        delta_note,
                        item.src_copies,
                        item.dst_copies,
                    )))? {
                        return Ok(());
                    }
                    if let Some(diag) = &item.diagnosis {
                        let diff_s = diag
                            .first_diff_offset
                            .map(|o| format!("0x{o:X} ({o} B)"))
                            .unwrap_or_else(|| "-".to_string());
                        if !pager.line(format!(
                            "      diagnose: src={}  bak={}  first_diff={}",
                            ui::badge(diag.src_verdict.as_badge()),
                            ui::badge(diag.dst_verdict.as_badge()),
                            diff_s,
                        ))? {
                            return Ok(());
                        }
                        if !pager.line(ui::dim(&format!("      -> {}", diag.recommended_action)))? {
                            return Ok(());
                        }
                        for iss in &diag.src_issues {
                            if !pager.line(ui::err(&format!("        src! {iss}")))? {
                                return Ok(());
                            }
                        }
                        for iss in &diag.dst_issues {
                            if !pager.line(ui::err(&format!("        bak! {iss}")))? {
                                return Ok(());
                            }
                        }
                    }
                }
                if report.items.len() > show_n
                    && !pager.line(ui::dim(&format!(
                        "  ... and {} more (use `--limit 0` to show all)",
                        report.items.len() - show_n
                    )))?
                {
                    return Ok(());
                }
            }
            if let Some(first_pair) = report.by_pair.first() {
                pager.line(format!(
                    "\n{}",
                    ui::section("Next steps (preview with `-n`):")
                ))?;
                pager.line(ui::dim(&format!(
                    "  wingpv conflict {} --backup {} --diagnose",
                    first_pair.src_storage_id, first_pair.dst_storage_id
                )))?;
                pager.line(ui::dim(&format!(
                    "  wingpv conflict {} --backup {} --resolve use-backup -n",
                    first_pair.src_storage_id, first_pair.dst_storage_id
                )))?;
                pager.line(ui::dim(&format!(
                    "  wingpv conflict {} --backup {} --resolve trash --only-corrupt --allow-last-copy -n",
                    first_pair.src_storage_id, first_pair.dst_storage_id
                )))?;
            }
        }
    }
    Ok(())
}

pub(super) fn print_remove_src(
    report: &ConflictRemoveSrcReport,
    format: OutputFormat,
) -> Result<()> {
    match format {
        OutputFormat::Json => crate::common::print_json(report)?,
        OutputFormat::Jsonl => crate::common::print_json_lines(&report.items)?,
        OutputFormat::Text => {
            let prefix = if report.dry_run { "[dry-run] " } else { "" };
            println!(
                "{prefix}Conflict Resolve ({}): matched={} succeeded={} would_apply={} bytes={} last_copy={} skipped={} errors={}",
                report.mode,
                report.matched,
                report.succeeded,
                report.would_apply,
                human_bytes(report.total_bytes),
                report.last_copy_count,
                report.skipped,
                report.errors
            );
            for item in &report.items {
                let rid = item
                    .record_id
                    .map(|id| format!(" #{id}"))
                    .unwrap_or_default();
                let warn = if item.is_last_copy {
                    " [LAST COPY!]"
                } else {
                    ""
                };
                let detail = item
                    .detail
                    .as_deref()
                    .map(|d| format!(" — {d}"))
                    .unwrap_or_default();
                println!(
                    "  - [{:<17}]{} {} ({}){}{}",
                    item.status,
                    rid,
                    fmt_vault_path(&item.src_storage_id, &item.rel_path),
                    human_bytes(item.byte_size),
                    warn,
                    detail
                );
            }
        }
    }

    Ok(())
}

pub(super) fn print_resolve_conflict_report(
    report: &ResolveConflictReport,
    format: OutputFormat,
) -> Result<()> {
    match format {
        OutputFormat::Json => crate::common::print_json(report)?,
        OutputFormat::Jsonl => println!("{}", serde_json::to_string(report)?),
        OutputFormat::Text => {
            let prefix = if report.dry_run { "[dry-run] " } else { "" };
            match report.mode {
                ResolveConflictMode::UseBackup => {
                    println!("{prefix}Resolve conflict (use-backup):");
                    if let (Some(dst_st), Some(dst_rel)) =
                        (&report.dst_storage_id, &report.dst_rel_path)
                    {
                        println!(
                            "  from (backup)  : {} ({}, {})",
                            fmt_vault_path(dst_st, dst_rel),
                            human_bytes(report.dst_byte_size.unwrap_or(0).max(0) as u64),
                            report.dst_resolution.as_deref().unwrap_or("-")
                        );
                    }
                    println!(
                        "  to   (replace) : {} ({}, {})",
                        fmt_vault_path(&report.src_storage_id, &report.src_rel_path),
                        human_bytes(report.src_byte_size.max(0) as u64),
                        report.src_resolution.as_deref().unwrap_or("-")
                    );
                    if let Some(ref qp) = report.quarantine_path {
                        if let Some(qid) = report.quarantine_record_id {
                            println!("  quarantined old: #{qid} -> {qp}");
                        } else {
                            println!("  quarantine plan: {qp}");
                        }
                    }
                    if let Some(jid) = report.resolved_journal_id {
                        if report.dry_run {
                            println!("  journal to resolve : #{jid}");
                        } else {
                            println!("  journal resolved   : #{jid}");
                        }
                    }
                }
                ResolveConflictMode::Rename => {
                    println!("{prefix}Resolve conflict (rename):");
                    println!(
                        "  from: {}",
                        fmt_vault_path(&report.src_storage_id, &report.src_rel_path)
                    );
                    if let Some(ref new_rel) = report.renamed_rel_path {
                        println!(
                            "  to  : {}",
                            fmt_vault_path(&report.src_storage_id, new_rel)
                        );
                    }
                    if let Some(jid) = report.resolved_journal_id {
                        if report.dry_run {
                            println!("  journal to resolve : #{jid}");
                        } else {
                            println!("  journal resolved   : #{jid}");
                        }
                    }
                }
                ResolveConflictMode::Quarantine | ResolveConflictMode::Trash => {
                    unreachable!("handled by cmd_conflict_remove_src");
                }
            }
            if report.dry_run {
                if report.mode == ResolveConflictMode::UseBackup && report.quarantine_path.is_none()
                {
                    println!(
                        "\nRun without `--dry-run` and pass `--quarantine-dir <DIR>` (or configure a `tier = \"quarantine\"` storage) to apply."
                    );
                } else {
                    println!("\nRun without `--dry-run` to apply.");
                }
            }
        }
    }
    Ok(())
}

pub(super) fn print_resolve_conflict_batch_report(
    report: &ResolveConflictBatchReport,
    limit: usize,
    has_quarantine_dest: bool,
    format: OutputFormat,
) -> Result<()> {
    match format {
        OutputFormat::Json => crate::common::print_json(report)?,
        OutputFormat::Jsonl => crate::common::print_json_lines(&report.items)?,
        OutputFormat::Text => {
            let prefix = if report.dry_run { "[dry-run] " } else { "" };
            let pfx_note = report
                .path_prefix
                .as_deref()
                .map(|p| format!("  prefix={p}"))
                .unwrap_or_default();
            println!(
                "{prefix}Batch conflict ({:?}): {} <- {}{}",
                report.mode, report.src_storage_id, report.dst_storage_id, pfx_note
            );
            println!(
                "  total_conflicts={}  eligible={}  resolved={}  skipped_src_not_smaller={}  failed={}",
                report.total_conflicts,
                report.eligible,
                report.resolved,
                report.skipped_src_not_smaller,
                report.failed
            );
            if report.mode == ResolveConflictMode::UseBackup && report.eligible > 0 {
                println!(
                    "  quarantine_bytes={}  restore_bytes={}",
                    human_bytes(report.quarantine_bytes),
                    human_bytes(report.restore_bytes)
                );
            }
            if !report.items.is_empty() {
                let show_n = if limit == 0 {
                    report.items.len()
                } else {
                    limit.min(report.items.len())
                };
                println!("\nItems (showing {} of {}):", show_n, report.items.len());
                for it in report.items.iter().take(show_n) {
                    let detail = it
                        .detail
                        .as_deref()
                        .map(|d| format!("  ({d})"))
                        .unwrap_or_default();
                    println!(
                        "  - [{}] {}  target={} ({}) <- backup={} ({}){}",
                        it.status,
                        it.rel_path,
                        human_bytes(it.src_byte_size.max(0) as u64),
                        it.src_resolution.as_deref().unwrap_or("-"),
                        human_bytes(it.dst_byte_size.max(0) as u64),
                        it.dst_resolution.as_deref().unwrap_or("-"),
                        detail
                    );
                }
            }
            if report.dry_run && report.eligible > 0 {
                if report.mode == ResolveConflictMode::UseBackup && !has_quarantine_dest {
                    println!(
                        "\nRun without `--dry-run` and pass `--quarantine-dir <DIR>` (or configure a `tier = \"quarantine\"` storage) to apply."
                    );
                } else {
                    println!("\nRun without `--dry-run` to apply.");
                }
            }
        }
    }
    Ok(())
}
