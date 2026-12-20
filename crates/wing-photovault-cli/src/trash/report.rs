use anyhow::Result;
use serde::Serialize;
use wing_photovault_db::{TrashRecordRow, TrashSummary};

use crate::cli::OutputFormat;
use crate::common::{fmt_vault_path, human_bytes};
use crate::ui;

#[derive(Debug, Clone, Serialize)]
pub(super) struct TrashListReport {
    pub(super) expired_only: bool,
    pub(super) retention_days: u32,
    pub(super) auto_clean: bool,
    pub(super) summary: TrashSummary,
    pub(super) items: Vec<TrashRecordRow>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct TrashActionItemResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) trash_record_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) quarantine_record_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) file_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) asset_id: Option<i64>,
    pub(super) storage_id: String,
    pub(super) rel_path: String,
    pub(super) byte_size: u64,
    pub(super) is_last_copy: bool,
    pub(super) status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct TrashActionReport {
    pub(super) action: String,
    pub(super) dry_run: bool,
    pub(super) matched: usize,
    pub(super) succeeded: usize,
    pub(super) would_apply: usize,
    pub(super) last_copy_count: usize,
    pub(super) skipped: usize,
    pub(super) errors: usize,
    pub(super) total_bytes: u64,
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub(super) deleted_orphan_assets: u64,
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub(super) deleted_orphan_contents: u64,
    pub(super) items: Vec<TrashActionItemResult>,
}

impl TrashActionReport {
    /// Only items that passed the action's checks contribute to the byte total.
    pub(super) fn count_applied_or_planned(&mut self, bytes: u64) {
        if self.dry_run {
            self.would_apply += 1;
        } else {
            self.succeeded += 1;
        }
        self.total_bytes += bytes;
    }
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

pub(super) fn print_trash_action_report(report: &TrashActionReport, format: OutputFormat) -> Result<()> {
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
                "{prefix}{}  ({})",
                ui::header(&format!("Trash ({})", report.action)),
                ui::accent(&human_bytes(report.total_bytes))
            ))?;
            pager.line(ui::dim(&format!(
                "  matched={}  succeeded={}  would_apply={}  last_copy={}  skipped={}  errors={}",
                report.matched,
                report.succeeded,
                report.would_apply,
                report.last_copy_count,
                report.skipped,
                report.errors
            )))?;
            if report.deleted_orphan_assets > 0 || report.deleted_orphan_contents > 0 {
                pager.line(ui::dim(&format!(
                    "  orphan cleanup: assets={}  contents={}",
                    report.deleted_orphan_assets, report.deleted_orphan_contents
                )))?;
            }
            for item in &report.items {
                let tid = item
                    .trash_record_id
                    .map(|id| format!(" {}", ui::accent(&format!("t#{id}"))))
                    .unwrap_or_default();
                let qid = item
                    .quarantine_record_id
                    .map(|id| format!(" {}", ui::accent(&format!("q#{id}"))))
                    .unwrap_or_default();
                let warn_tag = if item.is_last_copy {
                    format!(" {}", ui::badge("LAST-COPY"))
                } else {
                    String::new()
                };
                if !pager.line(format!(
                    "  - {}{}{} {} {}{}",
                    ui::badge_padded(&item.status, 17),
                    tid,
                    qid,
                    ui::path(&fmt_vault_path(&item.storage_id, &item.rel_path)),
                    ui::dim(&format!("({})", human_bytes(item.byte_size))),
                    warn_tag,
                ))? {
                    break;
                }
                if let Some(detail) = item.detail.as_deref() {
                    if !pager.line(ui::dim(&format!("      -> {detail}")))? {
                        break;
                    }
                }
            }
        }
    }
    if !report.dry_run && report.errors > 0 {
        anyhow::bail!(
            "trash ({}) finished with {} error(s) (see report above)",
            report.action,
            report.errors
        );
    }
    Ok(())
}
