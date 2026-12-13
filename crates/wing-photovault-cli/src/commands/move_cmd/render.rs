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
    pub(crate) items: Vec<MoveItemResult>,
}

pub(crate) fn print_move_folders(
    src_storage_id: &str,
    folders: &[wing_photovault_db::MoveFolderSummary],
    format: OutputFormat,
) -> Result<()> {
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(folders)?),
        OutputFormat::Jsonl => {
            for f in folders {
                println!("{}", serde_json::to_string(f)?);
            }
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
