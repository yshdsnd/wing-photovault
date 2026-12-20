mod json;
mod metrics;
mod request;
mod svg;
mod text;

#[cfg(test)]
mod tests;

use std::path::Path;

use anyhow::Result;

use crate::cli::OutputFormat;
use crate::common::{catalog, load_config_or_default};

pub(crate) use metrics::SummaryCacheLoader;
pub(crate) use request::StatsRequest;
pub(crate) use text::format_stats_text;

#[cfg(test)]
pub(crate) use metrics::calc_backup_percent;
#[cfg(test)]
pub(crate) use request::{
    GearStatsRequest, PhotosStatsRequest, StatsCategory, StatsCommonOpts, StorageStatsRequest,
};

pub(crate) fn cmd_stats(
    config_path: &Path,
    req: StatsRequest,
    format: OutputFormat,
) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }
    let db = catalog::read_only(&cfg)?;
    let cache = SummaryCacheLoader {
        db: &db,
        db_path: &cfg.general.db_path,
        db_gen: db.catalog_generation().unwrap_or(0),
        no_cache: req.common.no_cache,
        quiet: req.common.quiet,
    };
    let filter = req.to_db_filter();

    let stats_key = filter.cache_key("stats", "");
    let mut report = cache.load_or_compute(&stats_key, "統計", || {
        db.stats_filtered_uncached(&filter)
    })?;

    // Earlier summaries could contain all gear buckets.
    report.by_camera.truncate(30);
    report.by_lens.truncate(30);
    db.refresh_storage_observations(&mut report.by_storage, &cfg.host.id)?;

    let need_year = req.show_by_year() || req.export_timeline_svg().is_some();
    let need_gear = req.show_gear_history() || req.export_timeline_svg().is_some();
    let by_year = if need_year {
        let key = filter.cache_key("by_year", "");
        Some(cache.load_or_compute(&key, "年別統計", || db.stats_by_year_filtered(&filter))?)
    } else {
        None
    };

    let gear_history = if need_gear {
        let key = filter.cache_key("gear_history", "");
        Some(cache.load_or_compute(&key, "機材タイムライン", || {
            db.gear_history_filtered(&filter)
        })?)
    } else {
        None
    };

    let focal_dist = if req.show_focal_dist() || req.show_focal_35mm() {
        let mut crop_pairs: Vec<String> = cfg
            .stats
            .camera_crop_factors
            .iter()
            .map(|(k, v)| format!("{k}={v:.4}"))
            .collect();
        crop_pairs.sort();
        let crop_sig = crop_pairs.join(",");
        let key = filter.cache_key("focal_dist", &crop_sig);
        Some(cache.load_or_compute(&key, "焦点距離分布", || {
            db.focal_distribution_with_crops(&filter, &cfg.stats.camera_crop_factors)
        })?)
    } else {
        None
    };

    let coverage = if req.show_coverage() || req.export_coverage_svg().is_some() {
        Some(cache.load_or_compute("coverage", "ストレージカバレッジ", || {
            db.storage_coverage_matrix_uncached()
        })?)
    } else {
        None
    };

    let coverage_svg_written_path = match (req.export_coverage_svg(), &coverage) {
        (Some(cov_svg_path), Some(cov)) => Some(svg::export_coverage_svg(
            cov_svg_path,
            cov,
            req.coverage_by_bytes(),
        )?),
        _ => None,
    };

    let svg_written_path = match req.export_timeline_svg() {
        Some(svg_path) => {
            let gh = gear_history.as_ref().unwrap();
            let ys = by_year.as_deref().unwrap_or(&[]);
            Some(svg::export_timeline_svg(svg_path, &report, gh, ys, &req)?)
        }
        None => None,
    };

    let by_year_out = if req.show_by_year() {
        by_year.as_deref()
    } else {
        None
    };
    let gear_history_out = if req.show_gear_history() {
        gear_history.as_ref()
    } else {
        None
    };

    match format {
        OutputFormat::Json | OutputFormat::Jsonl => {
            json::emit_stats_json(&json::StatsJsonPayload {
                report: &report,
                by_year: by_year_out,
                gear_history: gear_history_out,
                focal_dist: focal_dist.as_ref(),
                coverage: coverage.as_ref(),
                timeline_svg_path: svg_written_path.as_deref(),
                coverage_svg_path: coverage_svg_written_path.as_deref(),
                stats_cfg: &cfg.stats,
                req: &req,
            })?;
        }
        OutputFormat::Text => {
            print!(
                "{}",
                format_stats_text(
                    &report,
                    by_year_out,
                    gear_history_out,
                    focal_dist.as_ref(),
                    &cfg.stats,
                    &req,
                )
            );
            if req.show_coverage() {
                if let Some(cov) = &coverage {
                    print!("{}", text::format_coverage_text(cov));
                }
            }
        }
    }
    Ok(())
}
