mod execute;
mod plan;
mod render;

use std::path::Path;

use anyhow::{Context, Result};
use wing_photovault_core::config::Config;

use crate::cli::{ImportArgs, OutputFormat};
use crate::ux;

pub(crate) use execute::{cmd_ingest, IngestOpts};

pub(crate) fn cmd_import(
    config_path: &Path,
    args: &ImportArgs,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let source = &args.source;
    let to_override = args.to.as_deref();
    let subdir = args.event.as_deref();
    let preserve_camera_dir = !args.no_camera_dir;
    let include_sidecars = !args.no_sidecars;
    let _ = args.yes;

    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;

    let dst_id = if let Some(explicit) = to_override {
        explicit.to_string()
    } else {
        let auto = ux::select_default_import_target(&cfg).ok_or_else(|| {
            anyhow::anyhow!(
                "オンラインの書き込み可能ストレージが見つかりません（--to で明示するか `wingpv setup` で登録してください）"
            )
        })?;
        if matches!(format, OutputFormat::Text) {
            println!(
                "取り込み先を自動選択しました: [{}] ({})",
                auto.id,
                auto.root.display()
            );
        }
        auto.id.clone()
    };

    // Non-destructive append-only import: start immediately (preview only when `-n/--dry-run` is specified)
    if matches!(format, OutputFormat::Text) {
        if args.dry_run {
            println!(
                "=== 取り込みプレビュー: {} -> [{}] ===",
                source.display(),
                dst_id
            );
        } else {
            println!(
                "=== 取り込み実行: {} -> [{}] ===",
                source.display(),
                dst_id
            );
        }
    }
    let report = cmd_ingest(
        config_path,
        IngestOpts {
            source,
            dst_storage_id: &dst_id,
            date_layout_raw: &args.layout,
            subdir,
            preserve_camera_dir,
            include_sidecars,
            workers_override: args.workers,
            dry_run: args.dry_run,
            quiet,
            emit_output: true,
        },
        format,
    )?;
    if !args.dry_run && report.errors > 0 {
        anyhow::bail!(
            "import finished with {} error(s) (see details above or run `wingpv journal --state failed`)",
            report.errors
        );
    }
    Ok(())
}
