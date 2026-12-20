use anyhow::Result;

use crate::cli::OutputFormat;
use crate::common::human_bytes;

use super::execute::IngestReport;

pub(super) fn render_ingest_report(report: &IngestReport, format: OutputFormat) -> Result<()> {
    match format {
        OutputFormat::Json => {
            crate::common::print_json(report)?;
        }
        OutputFormat::Jsonl => crate::common::print_json_lines(&report.items)?,
        OutputFormat::Text => {
            let prefix = if report.dry_run { "[dry-run] " } else { "" };
            println!(
                "{prefix}Import {} -> [{}] ({:.2}s): discovered={} copied={} would_copy={} skipped_in_catalog={} skipped_identical={} conflicts={} errors={} bytes={} paired={}",
                report.source,
                report.dst_storage_id,
                report.elapsed_ms as f64 / 1000.0,
                report.discovered,
                report.copied,
                report.would_copy,
                report.skipped_in_catalog,
                report.skipped_identical,
                report.conflicts,
                report.errors,
                human_bytes(report.bytes_copied),
                report.raw_jpeg_merged
            );
            for item in report.items.iter().take(30) {
                let dst = item.dst_rel_path.as_deref().unwrap_or("-");
                let detail = item
                    .detail
                    .as_deref()
                    .map(|d| format!(" ({d})"))
                    .unwrap_or_default();
                println!(
                    "  - [{:<18}] {} -> {}{}",
                    item.status, item.src_path, dst, detail
                );
            }
            if report.items.len() > 30 {
                println!("  ... and {} more item(s)", report.items.len() - 30);
            }
        }
    }
    Ok(())
}
