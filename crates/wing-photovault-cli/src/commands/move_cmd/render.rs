use anyhow::Result;
use serde::Serialize;

use crate::cli::OutputFormat;
use crate::common::human_bytes;
use crate::ui;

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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) stopped_by_control: bool,
    pub(crate) items: Vec<MoveItemResult>,
}

pub(crate) fn print_move_folders(
    src_storage_id: &str,
    folders: &[wing_photovault_db::MoveFolderSummary],
    format: OutputFormat,
) -> Result<()> {
    match format {
        OutputFormat::Json => crate::common::print_json(folders)?,
        OutputFormat::Jsonl => {
            crate::common::print_json_lines(folders)?;
        }
        OutputFormat::Text => {
            let total_bytes: u64 = folders.iter().map(|f| f.bytes).sum();
            let total_files: u64 = folders.iter().map(|f| f.files).sum();
            println!(
                "Folders on [{src_storage_id}] ({} folders, {} files, {}, oldest-first):",
                folders.len(),
                total_files,
                human_bytes(total_bytes)
            );
            for f in folders {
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
    Ok(())
}

pub(crate) fn print_move_report(report: &MoveReport, format: OutputFormat) -> Result<()> {
    match format {
        OutputFormat::Json => crate::common::print_json(report)?,
        OutputFormat::Jsonl => crate::common::print_json_lines(&report.items)?,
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

pub(super) fn render_tier_list_report(
    report: &TierListReport,
    format: OutputFormat,
) -> Result<()> {
    match format {
        OutputFormat::Json => crate::common::print_json(report)?,
        OutputFormat::Jsonl => {
            crate::common::print_json_lines(&report.storages)?;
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
    Ok(())
}

pub(super) fn render_empty_multi_move_report(dry_run: bool, format: OutputFormat) -> Result<()> {
    match format {
        OutputFormat::Json => {
            #[derive(Serialize)]
            struct EmptyMultiMoveReport {
                dry_run: bool,
                total_actionable_files: usize,
                total_moved: usize,
                batches: Vec<MoveReport>,
            }
            crate::common::print_json(&EmptyMultiMoveReport {
                dry_run,
                total_actionable_files: 0,
                total_moved: 0,
                batches: Vec::new(),
            })?;
        }
        OutputFormat::Jsonl => {}
        OutputFormat::Text => {
            println!("No matching files found to move.");
        }
    }
    Ok(())
}

pub(super) fn render_multi_move_report(dry_run: bool, batches: Vec<MoveReport>) -> Result<()> {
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
        dry_run,
        total_actionable_files: batches.iter().map(|r| r.actionable_files).sum(),
        total_actionable_bytes: batches.iter().map(|r| r.actionable_bytes).sum(),
        total_moved: batches.iter().map(|r| r.moved).sum(),
        total_moved_bytes: batches.iter().map(|r| r.moved_bytes).sum(),
        total_conflicts: batches.iter().map(|r| r.conflicts).sum(),
        total_errors: batches.iter().map(|r| r.errors).sum(),
        batches,
    };
    crate::common::print_json(&multi)
}

pub(super) fn render_cascade_plan_preview(
    plan: &super::plan::CascadeMovePlan,
    dry_run: bool,
    format: OutputFormat,
) -> Result<bool> {
    if matches!(format, OutputFormat::Text) {
        let prefix = if dry_run { "[dry-run] " } else { "" };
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
            return Ok(true);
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
                    crate::common::fmt_vault_path(&e.storage_id, &e.folder),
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
    } else if dry_run {
        crate::common::print_json(plan)?;
    }
    Ok(false)
}
