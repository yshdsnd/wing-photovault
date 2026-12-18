use crate::cli::*;
use crate::common::*;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use serde::Serialize;
use wing_photovault_core::config::StatsConfig;
use wing_photovault_core::coverage_svg::{
    render_coverage_svg, CoverageSvgInput, CoverageSvgMetric, CoverageSvgSegment,
    CoverageSvgStorage,
};
use wing_photovault_core::timeline_svg::{
    render_timeline_svg, AnnualBar, TimelineBar, TimelineSvgInput,
};
use wing_photovault_db::{
    Database, FocalDistributionReport, StatsFilter,
    StorageCoverageReport,
};

/// Common filters and display/cache options shared across all `wingpv stats` categories.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct StatsCommonOpts {
    pub(crate) show_percent: bool,
    pub(crate) year: Option<String>,
    pub(crate) camera: Option<String>,
    pub(crate) lens: Option<String>,
    pub(crate) no_cache: bool,
    pub(crate) quiet: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct StorageStatsRequest {
    pub(crate) show_by_domain: bool,
    pub(crate) show_by_format: bool,
    pub(crate) show_coverage: bool,
    pub(crate) coverage_by_bytes: bool,
    pub(crate) export_coverage_svg: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GearStatsRequest {
    pub(crate) show_gear_history: bool,
    pub(crate) show_cost_per_shot: bool,
    pub(crate) split_extenders: bool,
    pub(crate) export_timeline_svg: Option<PathBuf>,
    pub(crate) min_shots: i64,
    pub(crate) exclude_camera: Vec<String>,
}

impl Default for GearStatsRequest {
    fn default() -> Self {
        Self {
            show_gear_history: false,
            show_cost_per_shot: false,
            split_extenders: false,
            export_timeline_svg: None,
            min_shots: 100,
            exclude_camera: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PhotosStatsRequest {
    pub(crate) show_by_year: bool,
    pub(crate) show_focal_dist: bool,
    pub(crate) show_focal_35mm: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum StatsCategory {
    #[default]
    Summary,
    Storage(StorageStatsRequest),
    Gear(GearStatsRequest),
    Photos(PhotosStatsRequest),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct StatsRequest {
    pub(crate) common: StatsCommonOpts,
    pub(crate) category: StatsCategory,
}

impl StatsRequest {
    /// Single conversion entry point from parsed CLI [`StatsArgs`] into a categorized [`StatsRequest`].
    pub(crate) fn from_cli_args(args: StatsArgs, quiet: bool) -> Self {
        let common = StatsCommonOpts {
            show_percent: args.percent,
            year: args.year,
            camera: args.camera,
            lens: args.lens,
            no_cache: args.no_cache,
            quiet,
        };
        let category = match args.subcommand {
            None => StatsCategory::Summary,
            Some(StatsSubcommand::Storage {
                by_domain,
                by_format,
                coverage,
                coverage_metric,
                export_svg,
            }) => {
                let any_selected = by_domain || by_format || coverage || export_svg.is_some();
                StatsCategory::Storage(StorageStatsRequest {
                    show_by_domain: by_domain || !any_selected,
                    show_by_format: by_format || !any_selected,
                    show_coverage: coverage || !any_selected,
                    coverage_by_bytes: matches!(coverage_metric, CoverageMetric::Bytes),
                    export_coverage_svg: export_svg,
                })
            }
            Some(StatsSubcommand::Gear {
                history,
                cost,
                split_extenders,
                export_svg,
                min_shots,
                exclude_camera,
            }) => StatsCategory::Gear(GearStatsRequest {
                show_gear_history: history,
                show_cost_per_shot: cost,
                split_extenders,
                export_timeline_svg: export_svg,
                min_shots,
                exclude_camera,
            }),
            Some(StatsSubcommand::Photos {
                by_year,
                focal,
                focal_35mm,
            }) => {
                let any_selected = by_year || focal || focal_35mm;
                StatsCategory::Photos(PhotosStatsRequest {
                    show_by_year: by_year || !any_selected,
                    show_focal_dist: focal || !any_selected,
                    show_focal_35mm: focal_35mm,
                })
            }
        };
        Self { common, category }
    }

    pub(crate) fn to_db_filter(&self) -> StatsFilter {
        StatsFilter {
            year: self.common.year.clone(),
            camera: self.common.camera.clone(),
            lens: self.common.lens.clone(),
            split_extenders: self.split_extenders(),
        }
    }

    pub(crate) fn show_by_domain(&self) -> bool {
        matches!(&self.category, StatsCategory::Storage(s) if s.show_by_domain)
    }

    pub(crate) fn show_by_format(&self) -> bool {
        matches!(&self.category, StatsCategory::Storage(s) if s.show_by_format)
    }

    pub(crate) fn show_by_camera(&self) -> bool {
        matches!(&self.category, StatsCategory::Gear(_))
    }

    pub(crate) fn show_by_lens(&self) -> bool {
        matches!(&self.category, StatsCategory::Gear(_))
    }

    pub(crate) fn show_by_year(&self) -> bool {
        matches!(&self.category, StatsCategory::Photos(p) if p.show_by_year)
    }

    pub(crate) fn show_gear_history(&self) -> bool {
        matches!(&self.category, StatsCategory::Gear(g) if g.show_gear_history)
    }

    pub(crate) fn show_cost_per_shot(&self) -> bool {
        matches!(&self.category, StatsCategory::Gear(g) if g.show_cost_per_shot)
    }

    pub(crate) fn split_extenders(&self) -> bool {
        matches!(&self.category, StatsCategory::Gear(g) if g.split_extenders)
    }

    pub(crate) fn show_focal_dist(&self) -> bool {
        matches!(&self.category, StatsCategory::Photos(p) if p.show_focal_dist)
    }

    pub(crate) fn show_focal_35mm(&self) -> bool {
        matches!(&self.category, StatsCategory::Photos(p) if p.show_focal_35mm)
    }

    pub(crate) fn show_coverage(&self) -> bool {
        matches!(&self.category, StatsCategory::Storage(s) if s.show_coverage)
    }

    pub(crate) fn coverage_by_bytes(&self) -> bool {
        matches!(&self.category, StatsCategory::Storage(s) if s.coverage_by_bytes)
    }

    pub(crate) fn export_coverage_svg(&self) -> Option<&Path> {
        match &self.category {
            StatsCategory::Storage(s) => s.export_coverage_svg.as_deref(),
            _ => None,
        }
    }

    pub(crate) fn export_timeline_svg(&self) -> Option<&Path> {
        match &self.category {
            StatsCategory::Gear(g) => g.export_timeline_svg.as_deref(),
            _ => None,
        }
    }

    pub(crate) fn min_shots(&self) -> i64 {
        match &self.category {
            StatsCategory::Gear(g) => g.min_shots,
            _ => 100,
        }
    }

    pub(crate) fn exclude_camera(&self) -> &[String] {
        match &self.category {
            StatsCategory::Gear(g) => &g.exclude_camera,
            _ => &[],
        }
    }
}

pub(crate) fn calc_percent(part: i64, total: i64) -> f64 {
    if total <= 0 || part <= 0 {
        0.0
    } else {
        (part as f64 / total as f64) * 100.0
    }
}

/// Never round partial backup coverage (e.g. 400,959 / 400,960) up to 100.00%.
pub(crate) fn calc_backup_percent(backed_up: i64, total: i64) -> f64 {
    let pct = calc_percent(backed_up, total);
    if total > 0 && backed_up < total && pct >= 99.995 {
        99.99
    } else {
        pct
    }
}

pub(crate) fn round_pct2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

pub(crate) fn calc_cost_per_shot(price: Option<f64>, count: i64) -> Option<f64> {
    let p = price?;
    if count > 0 {
        Some(p / count as f64)
    } else {
        None
    }
}

pub(crate) fn format_cost_per_shot(cost: f64, currency: &str) -> String {
    if cost >= 100.0 {
        format!("{cost:.0} {currency}/shot")
    } else {
        format!("{cost:.1} {currency}/shot")
    }
}

pub(crate) fn format_stats_text(
    report: &wing_photovault_db::StatsReport,
    by_year: Option<&[wing_photovault_db::YearStatsRow]>,
    gear_history: Option<&wing_photovault_db::GearHistoryReport>,
    focal_dist: Option<&FocalDistributionReport>,
    stats_cfg: &StatsConfig,
    req: &StatsRequest,
) -> String {
    use std::fmt::Write as _;

    let show_percent = req.common.show_percent;
    let show_cost = req.show_cost_per_shot();
    let show_domain = req.show_by_domain();
    let show_format = req.show_by_format();
    let show_camera = req.show_by_camera();
    let show_lens = req.show_by_lens();
    let currency = if stats_cfg.currency.trim().is_empty() {
        "JPY"
    } else {
        stats_cfg.currency.trim()
    };

    let mut out = String::new();
    let mut filter_parts: Vec<String> = Vec::new();
    if let Some(y) = &req.common.year {
        filter_parts.push(format!("year={y}"));
    }
    if let Some(c) = &req.common.camera {
        filter_parts.push(format!("camera~\"{c}\""));
    }
    if let Some(l) = &req.common.lens {
        filter_parts.push(format!("lens~\"{l}\""));
    }
    if !filter_parts.is_empty() {
        let _ = writeln!(out, "Filter            : {}", filter_parts.join(", "));
    }
    let _ = writeln!(out, "Logical Assets    : {}", report.total_assets);
    let _ = writeln!(out, "Unique Contents   : {}", report.total_contents);
    let unbacked = (report.total_contents - report.backed_up_contents).max(0);
    if show_percent {
        let bp = calc_backup_percent(report.backed_up_contents, report.total_contents);
        if unbacked > 0 {
            let _ = writeln!(
                out,
                "Backed-up Contents: {} / {} ({:.2}%, unbacked: {})",
                report.backed_up_contents, report.total_contents, bp, unbacked
            );
        } else {
            let _ = writeln!(
                out,
                "Backed-up Contents: {} / {} ({:.2}%)",
                report.backed_up_contents, report.total_contents, bp
            );
        }
    } else if unbacked > 0 {
        let _ = writeln!(
            out,
            "Backed-up Contents: {} / {} (unbacked: {})",
            report.backed_up_contents, report.total_contents, unbacked
        );
    } else {
        let _ = writeln!(
            out,
            "Backed-up Contents: {} / {}",
            report.backed_up_contents, report.total_contents
        );
    }
    let _ = writeln!(
        out,
        "Physical Files    : {} ({})",
        report.total_present_files,
        human_bytes(report.total_present_bytes.max(0) as u64)
    );
    if report.by_backup_domain.len() >= 2 || report.backed_up_2plus_domains > 0 {
        if show_percent {
            let p2 = calc_backup_percent(report.backed_up_2plus_domains, report.total_contents);
            let _ = writeln!(
                out,
                "2+ Backup Domains : {} / {} ({:.2}%)",
                report.backed_up_2plus_domains, report.total_contents, p2
            );
        } else {
            let _ = writeln!(
                out,
                "2+ Backup Domains : {} / {}",
                report.backed_up_2plus_domains, report.total_contents
            );
        }
        if show_domain {
            let _ = writeln!(out, "\nBy Backup Domain (Unique Contents):");
            for d in &report.by_backup_domain {
                let pct_col = if show_percent {
                    format!(
                        " ({:>6.2}%)",
                        calc_backup_percent(d.count, report.total_contents)
                    )
                } else {
                    String::new()
                };
                let _ = writeln!(
                    out,
                    "  - {:<20} {:>8} contents{}  ({})",
                    d.label,
                    d.count,
                    pct_col,
                    human_bytes(d.total_bytes.max(0) as u64)
                );
            }
        }
    }

    if show_format {
        let _ = writeln!(out, "\nBy Format:");
        for b in &report.by_format {
            if show_percent {
                let cnt_p = calc_percent(b.count, report.total_present_files);
                let bytes_p = calc_percent(b.total_bytes, report.total_present_bytes);
                let _ = writeln!(
                    out,
                    "  - {:<10} {:>8} files ({:>6.2}%)  ({}, {:>6.2}%)",
                    b.label,
                    b.count,
                    cnt_p,
                    human_bytes(b.total_bytes.max(0) as u64),
                    bytes_p
                );
            } else {
                let _ = writeln!(
                    out,
                    "  - {:<10} {:>8} files  ({})",
                    b.label,
                    b.count,
                    human_bytes(b.total_bytes.max(0) as u64)
                );
            }
        }
    }

    if show_camera {
        let _ = writeln!(out, "\nBy Camera (Assets):");
        for b in &report.by_camera {
            let pct_col = if show_percent {
                format!("  ({:>6.2}%)", calc_percent(b.count, report.total_assets))
            } else {
                String::new()
            };
            let cost_col = if show_cost {
                calc_cost_per_shot(stats_cfg.camera_prices.get(&b.label).copied(), b.count)
                    .map(|c| format!("  [{}]", format_cost_per_shot(c, currency)))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            let _ = writeln!(out, "  - {:<32} {:>8}{}{}", b.label, b.count, pct_col, cost_col);
        }
    }

    if show_lens {
        if req.split_extenders() {
            let _ = writeln!(out, "\nBy Lens (Assets, split extenders):");
        } else {
            let _ = writeln!(out, "\nBy Lens (Assets):");
        }
        for b in &report.by_lens {
            let pct_col = if show_percent {
                format!("  ({:>6.2}%)", calc_percent(b.count, report.total_assets))
            } else {
                String::new()
            };
            let cost_col = if show_cost {
                calc_cost_per_shot(stats_cfg.lens_prices.get(&b.label).copied(), b.count)
                    .map(|c| format!("  [{}]", format_cost_per_shot(c, currency)))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            let _ = writeln!(out, "  - {:<32} {:>8}{}{}", b.label, b.count, pct_col, cost_col);
        }
    }

    if let Some(years) = by_year {
        let _ = writeln!(out, "\nBy Year (Assets):");
        for y in years {
            let pct_col = if show_percent {
                format!(" ({:>6.2}%)", calc_percent(y.assets, report.total_assets))
            } else {
                String::new()
            };
            let cam = y.top_camera.as_deref().unwrap_or("-");
            let lens = y.top_lens.as_deref().unwrap_or("-");
            let _ = writeln!(
                out,
                "  - {:<9} {:>8}{}  ({:>3} days)  top_camera={:<22}  top_lens={}",
                y.year, y.assets, pct_col, y.active_days, cam, lens
            );
        }
    }

    if let Some(gh) = gear_history {
        let _ = writeln!(out, "\nCamera Timeline (by first capture):");
        for c in &gh.cameras {
            let span = format!(
                "{} .. {}",
                c.first_captured.as_deref().unwrap_or("----------"),
                c.last_captured.as_deref().unwrap_or("----------")
            );
            let pct_col = if show_percent {
                format!(" ({:>6.2}%)", calc_percent(c.assets, report.total_assets))
            } else {
                String::new()
            };
            let cost_col = if show_cost {
                calc_cost_per_shot(stats_cfg.camera_prices.get(&c.name).copied(), c.assets)
                    .map(|cost| format!("  [{}]", format_cost_per_shot(cost, currency)))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            let partner = c.top_partner.as_deref().unwrap_or("-");
            let _ = writeln!(
                out,
                "  - {:<26}  {}  {:>8}{}  ({:>4} days)  top_lens={}{}",
                c.name, span, c.assets, pct_col, c.active_days, partner, cost_col
            );
        }

        if req.split_extenders() {
            let _ = writeln!(out, "\nLens Timeline (by first capture, split extenders):");
        } else {
            let _ = writeln!(out, "\nLens Timeline (by first capture):");
        }
        for l in &gh.lenses {
            let span = format!(
                "{} .. {}",
                l.first_captured.as_deref().unwrap_or("----------"),
                l.last_captured.as_deref().unwrap_or("----------")
            );
            let pct_col = if show_percent {
                format!(" ({:>6.2}%)", calc_percent(l.assets, report.total_assets))
            } else {
                String::new()
            };
            let cost_col = if show_cost {
                calc_cost_per_shot(stats_cfg.lens_prices.get(&l.name).copied(), l.assets)
                    .map(|cost| format!("  [{}]", format_cost_per_shot(cost, currency)))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            let partner = l.top_partner.as_deref().unwrap_or("-");
            let _ = writeln!(
                out,
                "  - {:<44}  {}  {:>8}{}  ({:>4} days)  top_camera={}{}",
                l.name, span, l.assets, pct_col, l.active_days, partner, cost_col
            );
        }
    }

    if show_cost {
        let mut priced_items: Vec<(&str, &str, f64, i64, f64)> = Vec::new();
        for b in &report.by_camera {
            if let Some(&price) = stats_cfg.camera_prices.get(&b.label) {
                if let Some(cps) = calc_cost_per_shot(Some(price), b.count) {
                    priced_items.push(("camera", &b.label, price, b.count, cps));
                }
            }
        }
        for b in &report.by_lens {
            if let Some(&price) = stats_cfg.lens_prices.get(&b.label) {
                if let Some(cps) = calc_cost_per_shot(Some(price), b.count) {
                    priced_items.push(("lens", &b.label, price, b.count, cps));
                }
            }
        }
        let _ = writeln!(out, "\nCost Per Shot Summary ({currency}):");
        if priced_items.is_empty() {
            let _ = writeln!(
                out,
                "  (no matching gear prices configured in [stats.camera_prices] / [stats.lens_prices])"
            );
        } else {
            priced_items.sort_by(|a, b| a.4.total_cmp(&b.4));
            let total_spend: f64 = priced_items.iter().map(|x| x.2).sum();
            let best = priced_items.first().unwrap();
            let priciest = priced_items.last().unwrap();
            let _ = writeln!(
                out,
                "  - Matched priced gear : {} items (total {:.0} {currency})",
                priced_items.len(),
                total_spend
            );
            let _ = writeln!(
                out,
                "  - Best value          : [{}] {} — {} ({} assets)",
                best.0,
                best.1,
                format_cost_per_shot(best.4, currency),
                best.3
            );
            let _ = writeln!(
                out,
                "  - Priciest per shot   : [{}] {} — {} ({} assets)",
                priciest.0,
                priciest.1,
                format_cost_per_shot(priciest.4, currency),
                priciest.3
            );
        }
    }

    if let Some(fd) = focal_dist {
        if req.show_focal_dist() {
            let _ = writeln!(
                out,
                "\nFocal Length Distribution (Actual mm, Assets with EXIF focal length: {}):",
                fd.total_with_focal
            );
            if let (Some(mn), Some(mx), Some(avg)) = (fd.min_mm, fd.max_mm, fd.avg_mm) {
                let _ = writeln!(out, "  Range: {mn:.0}mm .. {mx:.0}mm  (avg: {avg:.1}mm)");
            }
            let max_bucket = fd.buckets.iter().map(|b| b.count).max().unwrap_or(0).max(1);
            for b in &fd.buckets {
                if b.count == 0 {
                    continue;
                }
                let bar_len = ((b.count as f64 / max_bucket as f64) * 28.0).round() as usize;
                let bar = "#".repeat(bar_len.max(1));
                let pct_col = if show_percent {
                    format!(" ({:>6.2}%)", calc_percent(b.count, fd.total_with_focal))
                } else {
                    String::new()
                };
                let _ = writeln!(out, "  - {:<10} {:>8}{}  {}", b.label, b.count, pct_col, bar);
            }
            if !fd.top_exact_mm.is_empty() {
                let _ = writeln!(out, "\nTop Exact Focal Lengths (rounded mm):");
                for e in &fd.top_exact_mm {
                    let pct_col = if show_percent {
                        format!(" ({:>6.2}%)", calc_percent(e.count, fd.total_with_focal))
                    } else {
                        String::new()
                    };
                    let _ = writeln!(out, "  - {:>4}mm     {:>8}{}", e.focal_mm, e.count, pct_col);
                }
            }
        }

        if let Some(eq) = &fd.equiv_35mm {
            if req.show_focal_35mm() || eq.converted_non_ff_count > 0 {
                let _ = writeln!(
                    out,
                    "\nFocal Length Distribution (35mm Equivalent, resolved: {} / {}, non-FF converted: {}):",
                    eq.resolved_count, fd.total_with_focal, eq.converted_non_ff_count
                );
                if let (Some(mn), Some(mx), Some(avg)) = (eq.min_mm, eq.max_mm, eq.avg_mm) {
                    let _ = writeln!(out, "  Range: {mn:.0}mm .. {mx:.0}mm  (avg: {avg:.1}mm eq)");
                }
                let max_bucket = eq.buckets.iter().map(|b| b.count).max().unwrap_or(0).max(1);
                for b in &eq.buckets {
                    if b.count == 0 {
                        continue;
                    }
                    let bar_len = ((b.count as f64 / max_bucket as f64) * 28.0).round() as usize;
                    let bar = "#".repeat(bar_len.max(1));
                    let pct_col = if show_percent {
                        format!(" ({:>6.2}%)", calc_percent(b.count, eq.resolved_count))
                    } else {
                        String::new()
                    };
                    let _ = writeln!(out, "  - {:<10} {:>8}{}  {}", b.label, b.count, pct_col, bar);
                }
                if !eq.top_exact_mm.is_empty() {
                    let _ = writeln!(out, "\nTop Exact 35mm-Equivalent Focal Lengths (rounded mm):");
                    for e in &eq.top_exact_mm {
                        let pct_col = if show_percent {
                            format!(" ({:>6.2}%)", calc_percent(e.count, eq.resolved_count))
                        } else {
                            String::new()
                        };
                        let _ = writeln!(out, "  - {:>4}mm eq  {:>8}{}", e.focal_mm, e.count, pct_col);
                    }
                }
                if !eq.applied_crop_factors.is_empty() {
                    let _ = writeln!(out, "\nNon-Full-Frame Crop Factors Applied:");
                    for c in eq.applied_crop_factors.iter().take(12) {
                        let _ = writeln!(
                            out,
                            "  - {:<28} {:>5.2}x  ({:<7} {:>8} assets)",
                            c.camera,
                            c.crop_factor,
                            format!("{},", c.source),
                            c.count
                        );
                    }
                    if eq.applied_crop_factors.len() > 12 {
                        let _ = writeln!(
                            out,
                            "  ... and {} more non-FF camera(s)",
                            eq.applied_crop_factors.len() - 12
                        );
                    }
                }
                if eq.unresolved_count > 0 {
                    let _ = writeln!(
                        out,
                        "  Note: {} asset(s) excluded from 35mm eq (unknown crop factor: {}; set [stats.camera_crop_factors] to include)",
                        eq.unresolved_count,
                        eq.unresolved_cameras.join(", ")
                    );
                }
            } else if req.show_focal_dist() && eq.resolved_count > 0 {
                let _ = writeln!(
                    out,
                    "\n35mm Equivalent: all {} resolved asset(s) are Full Frame (1.0x)",
                    eq.resolved_count
                );
            }
        }
    }

    out
}

pub(crate) fn is_extender_label(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("extender ")
        || lower.starts_with("teleconverter ")
        || lower.starts_with("tc-")
        || lower.starts_with("tc ")
}

/// Shared CLI helper for generation-scoped summary cache read / compute / best-effort save.
///
/// Spinner presentation stays in the CLI layer while cache storage and generation fencing
/// remain in `wing-photovault-db`. Intentionally does NOT cover `check`'s separate cache policy.
pub(crate) struct SummaryCacheLoader<'a> {
    pub(crate) db: &'a Database,
    pub(crate) db_path: &'a Path,
    pub(crate) db_gen: i64,
    pub(crate) no_cache: bool,
    pub(crate) quiet: bool,
}

impl<'a> SummaryCacheLoader<'a> {
    pub(crate) fn load_or_compute<T, F>(
        &self,
        cache_key: &str,
        spinner_label: &str,
        compute: F,
    ) -> Result<T>
    where
        T: Serialize + DeserializeOwned,
        F: FnOnce() -> wing_photovault_db::DbResult<T>,
    {
        if !self.no_cache {
            if let Some(cached) = self.db.read_summary_cache::<T>(cache_key)? {
                return Ok(cached);
            }
            let sp = start_spinner(self.quiet, &format!("{spinner_label}を集計中..."));
            let computed = compute()?;
            sp.finish_and_clear();
            Database::try_cache_summary_at_path(self.db_path, cache_key, self.db_gen, &computed);
            Ok(computed)
        } else {
            let sp = start_spinner(self.quiet, &format!("{spinner_label}を再計算中..."));
            let computed = compute()?;
            sp.finish_and_clear();
            Ok(computed)
        }
    }
}

pub(crate) fn cmd_stats(
    config_path: &Path,
    req: StatsRequest,
    format: OutputFormat,
) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }
    let db = Database::open_read_only(&cfg.general.db_path)?.with_host(&cfg.host.id);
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

    // Pre-E1 v11 summaries could contain all gear buckets.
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

    let mut coverage_svg_written_path: Option<String> = None;
    if let (Some(cov_svg_path), Some(cov)) = (req.export_coverage_svg(), &coverage) {
        let metric = if req.coverage_by_bytes() {
            CoverageSvgMetric::Bytes
        } else {
            CoverageSvgMetric::Count
        };
        let svg_input = CoverageSvgInput {
            title: "WING PhotoVault — Storage Coverage & Overlap Map".to_string(),
            subtitle: String::new(),
            metric,
            total_contents: cov.total_contents,
            total_bytes: cov.total_bytes,
            backed_up_contents: cov.backed_up_contents,
            backed_up_bytes: cov.backed_up_bytes,
            backed_up_2plus_contents: cov.backed_up_2plus_contents,
            unbacked_contents: cov.unbacked_contents,
            unbacked_bytes: cov.unbacked_bytes,
            local_overlap_contents: cov.local_overlap_contents,
            local_overlap_bytes: cov.local_overlap_bytes,
            storages: cov
                .storages
                .iter()
                .map(|s| CoverageSvgStorage {
                    storage_id: s.storage_id.clone(),
                    tier: s.tier.clone(),
                    media_type: s.media_type.clone(),
                    priority: s.priority,
                    is_backup: s.is_backup,
                    present_contents: s.present_contents,
                    total_bytes: s.total_bytes,
                })
                .collect(),
            segments: cov
                .segments
                .iter()
                .map(|seg| CoverageSvgSegment {
                    storage_ids: seg.storage_ids.clone(),
                    content_count: seg.content_count,
                    total_bytes: seg.total_bytes,
                    has_backup: seg.has_backup,
                    backup_domains: seg.backup_domains,
                    local_copy_count: seg.local_copy_count,
                })
                .collect(),
        };
        let svg_content = render_coverage_svg(&svg_input);
        if let Some(parent) = cov_svg_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        std::fs::write(cov_svg_path, svg_content)
            .with_context(|| format!("failed to write coverage SVG: {}", cov_svg_path.display()))?;
        let path_str = cov_svg_path.to_string_lossy().into_owned();
        eprintln!(
            "Exported storage coverage SVG ({}): {} ({} storages, {} segments)",
            metric.label_ja(),
            path_str,
            cov.storages.len(),
            cov.segments.len()
        );
        coverage_svg_written_path = Some(path_str);
    }

    let mut svg_written_path: Option<String> = None;
    if let Some(svg_path) = req.export_timeline_svg() {
        let gh = gear_history.as_ref().unwrap();
        let ys = by_year.as_deref().unwrap_or(&[]);
        let min_shots = req.min_shots().max(1);
        let excluded: Vec<String> = req
            .exclude_camera()
            .iter()
            .map(|s| s.to_ascii_lowercase())
            .collect();

        let cameras: Vec<TimelineBar> = gh
            .cameras
            .iter()
            .filter(|c| c.assets >= min_shots && c.first_captured.is_some())
            .filter(|c| {
                let lower = c.name.to_ascii_lowercase();
                !excluded.iter().any(|ex| lower.contains(ex))
            })
            .map(|c| TimelineBar {
                name: c.name.clone(),
                first_date: c.first_captured.clone().unwrap_or_default(),
                last_date: c.last_captured.clone().unwrap_or_default(),
                shots: c.assets,
                active_days: c.active_days,
            })
            .collect();

        let mut lenses: Vec<TimelineBar> = Vec::new();
        let mut extenders: Vec<TimelineBar> = Vec::new();
        for l in &gh.lenses {
            if l.assets < min_shots || l.first_captured.is_none() {
                continue;
            }
            let bar = TimelineBar {
                name: l.name.clone(),
                first_date: l.first_captured.clone().unwrap_or_default(),
                last_date: l.last_captured.clone().unwrap_or_default(),
                shots: l.assets,
                active_days: l.active_days,
            };
            if req.split_extenders() && is_extender_label(&l.name) {
                extenders.push(bar);
            } else {
                lenses.push(bar);
            }
        }

        let annual: Vec<AnnualBar> = ys
            .iter()
            .filter_map(|y| {
                let yr = y.year.parse::<i32>().ok()?;
                Some(AnnualBar {
                    year: yr,
                    shots: y.assets,
                })
            })
            .collect();

        let (min_y, max_y) = annual
            .iter()
            .fold((i32::MAX, i32::MIN), |(mn, mx), a| (mn.min(a.year), mx.max(a.year)));
        let title = if min_y <= max_y {
            format!("Camera & Lens History ({min_y} - {max_y})")
        } else {
            "Camera & Lens History".to_string()
        };
        let subtitle = format!(
            "{} assets / {} files ({})  |  min_shots >= {}{}",
            report.total_assets,
            report.total_present_files,
            human_bytes(report.total_present_bytes.max(0) as u64),
            min_shots,
            if req.split_extenders() { "  |  --split-extenders" } else { "" }
        );

        let svg = render_timeline_svg(&TimelineSvgInput {
            title,
            subtitle,
            cameras,
            lenses,
            extenders,
            annual,
        });
        if let Some(parent) = svg_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        std::fs::write(svg_path, svg)?;
        svg_written_path = Some(svg_path.to_string_lossy().into_owned());
        eprintln!("Exported SVG timeline -> {}", svg_path.display());
    }

    let show_percent = req.common.show_percent;
    let show_cost = req.show_cost_per_shot();
    let split_extenders = req.split_extenders();
    let currency = if cfg.stats.currency.trim().is_empty() {
        "JPY"
    } else {
        cfg.stats.currency.trim()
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
            if !show_percent
                && !show_cost
                && !split_extenders
                && by_year_out.is_none()
                && gear_history_out.is_none()
                && focal_dist.is_none()
                && svg_written_path.is_none()
                && coverage.is_none()
                && coverage_svg_written_path.is_none()
            {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                #[derive(Serialize)]
                struct FormatBucketJson<'a> {
                    label: &'a str,
                    count: i64,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    count_percent: Option<f64>,
                    total_bytes: i64,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    bytes_percent: Option<f64>,
                }
                #[derive(Serialize)]
                struct AssetBucketJson<'a> {
                    label: &'a str,
                    count: i64,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    percent: Option<f64>,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    purchase_price: Option<f64>,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    cost_per_shot: Option<f64>,
                }
                #[derive(Serialize)]
                struct YearStatsJson<'a> {
                    year: &'a str,
                    assets: i64,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    percent: Option<f64>,
                    active_days: i64,
                    top_camera: Option<&'a str>,
                    top_lens: Option<&'a str>,
                }
                #[derive(Serialize)]
                struct GearTimelineJson<'a> {
                    name: &'a str,
                    assets: i64,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    percent: Option<f64>,
                    active_days: i64,
                    first_captured: Option<&'a str>,
                    last_captured: Option<&'a str>,
                    top_partner: Option<&'a str>,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    purchase_price: Option<f64>,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    cost_per_shot: Option<f64>,
                }
                #[derive(Serialize)]
                struct GearHistoryJson<'a> {
                    cameras: Vec<GearTimelineJson<'a>>,
                    lenses: Vec<GearTimelineJson<'a>>,
                }
                #[derive(Serialize)]
                struct StatsReportExtended<'a> {
                    total_assets: i64,
                    total_contents: i64,
                    total_present_files: i64,
                    total_present_bytes: i64,
                    backed_up_contents: i64,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    backed_up_percent: Option<f64>,
                    backed_up_2plus_domains: i64,
                    by_backup_domain: &'a [wing_photovault_db::BucketCount],
                    #[serde(skip_serializing_if = "Option::is_none")]
                    currency: Option<&'a str>,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    split_extenders: Option<bool>,
                    by_format: Vec<FormatBucketJson<'a>>,
                    by_camera: Vec<AssetBucketJson<'a>>,
                    by_lens: Vec<AssetBucketJson<'a>>,
                    by_storage: &'a [wing_photovault_db::StorageStatsRow],
                    #[serde(skip_serializing_if = "Option::is_none")]
                    by_year: Option<Vec<YearStatsJson<'a>>>,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    gear_history: Option<GearHistoryJson<'a>>,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    focal_distribution: Option<&'a FocalDistributionReport>,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    timeline_svg_path: Option<&'a str>,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    storage_coverage: Option<&'a StorageCoverageReport>,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    coverage_svg_path: Option<&'a str>,
                }

                let enriched = StatsReportExtended {
                    total_assets: report.total_assets,
                    total_contents: report.total_contents,
                    total_present_files: report.total_present_files,
                    total_present_bytes: report.total_present_bytes,
                    backed_up_contents: report.backed_up_contents,
                    backed_up_percent: show_percent.then(|| {
                        round_pct2(calc_backup_percent(
                            report.backed_up_contents,
                            report.total_contents,
                        ))
                    }),
                    backed_up_2plus_domains: report.backed_up_2plus_domains,
                    by_backup_domain: &report.by_backup_domain,
                    currency: show_cost.then_some(currency),
                    split_extenders: split_extenders.then_some(true),
                    by_format: report
                        .by_format
                        .iter()
                        .map(|b| FormatBucketJson {
                            label: &b.label,
                            count: b.count,
                            count_percent: show_percent.then(|| {
                                round_pct2(calc_percent(b.count, report.total_present_files))
                            }),
                            total_bytes: b.total_bytes,
                            bytes_percent: show_percent.then(|| {
                                round_pct2(calc_percent(b.total_bytes, report.total_present_bytes))
                            }),
                        })
                        .collect(),
                    by_camera: report
                        .by_camera
                        .iter()
                        .map(|b| {
                            let price = show_cost
                                .then(|| cfg.stats.camera_prices.get(&b.label).copied())
                                .flatten();
                            AssetBucketJson {
                                label: &b.label,
                                count: b.count,
                                percent: show_percent.then(|| {
                                    round_pct2(calc_percent(b.count, report.total_assets))
                                }),
                                purchase_price: price,
                                cost_per_shot: calc_cost_per_shot(price, b.count).map(round_pct2),
                            }
                        })
                        .collect(),
                    by_lens: report
                        .by_lens
                        .iter()
                        .map(|b| {
                            let price = show_cost
                                .then(|| cfg.stats.lens_prices.get(&b.label).copied())
                                .flatten();
                            AssetBucketJson {
                                label: &b.label,
                                count: b.count,
                                percent: show_percent.then(|| {
                                    round_pct2(calc_percent(b.count, report.total_assets))
                                }),
                                purchase_price: price,
                                cost_per_shot: calc_cost_per_shot(price, b.count).map(round_pct2),
                            }
                        })
                        .collect(),
                    by_storage: &report.by_storage,
                    by_year: by_year_out.map(|list| {
                        list.iter()
                            .map(|y| YearStatsJson {
                                year: &y.year,
                                assets: y.assets,
                                percent: show_percent.then(|| {
                                    round_pct2(calc_percent(y.assets, report.total_assets))
                                }),
                                active_days: y.active_days,
                                top_camera: y.top_camera.as_deref(),
                                top_lens: y.top_lens.as_deref(),
                            })
                            .collect()
                    }),
                    gear_history: gear_history_out.map(|gh| GearHistoryJson {
                        cameras: gh
                            .cameras
                            .iter()
                            .map(|c| {
                                let price = show_cost
                                    .then(|| cfg.stats.camera_prices.get(&c.name).copied())
                                    .flatten();
                                GearTimelineJson {
                                    name: &c.name,
                                    assets: c.assets,
                                    percent: show_percent.then(|| {
                                        round_pct2(calc_percent(c.assets, report.total_assets))
                                    }),
                                    active_days: c.active_days,
                                    first_captured: c.first_captured.as_deref(),
                                    last_captured: c.last_captured.as_deref(),
                                    top_partner: c.top_partner.as_deref(),
                                    purchase_price: price,
                                    cost_per_shot: calc_cost_per_shot(price, c.assets)
                                        .map(round_pct2),
                                }
                            })
                            .collect(),
                        lenses: gh
                            .lenses
                            .iter()
                            .map(|l| {
                                let price = show_cost
                                    .then(|| cfg.stats.lens_prices.get(&l.name).copied())
                                    .flatten();
                                GearTimelineJson {
                                    name: &l.name,
                                    assets: l.assets,
                                    percent: show_percent.then(|| {
                                        round_pct2(calc_percent(l.assets, report.total_assets))
                                    }),
                                    active_days: l.active_days,
                                    first_captured: l.first_captured.as_deref(),
                                    last_captured: l.last_captured.as_deref(),
                                    top_partner: l.top_partner.as_deref(),
                                    purchase_price: price,
                                    cost_per_shot: calc_cost_per_shot(price, l.assets)
                                        .map(round_pct2),
                                }
                            })
                            .collect(),
                    }),
                    focal_distribution: focal_dist.as_ref(),
                    timeline_svg_path: svg_written_path.as_deref(),
                    storage_coverage: coverage.as_ref(),
                    coverage_svg_path: coverage_svg_written_path.as_deref(),
                };
                println!("{}", serde_json::to_string_pretty(&enriched)?);
            }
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
                    &req
                )
            );
            if req.show_coverage() {
                if let Some(cov) = &coverage {
                    println!("\nStorage Coverage & Overlap Matrix:");
                    println!(
                        "  Total: {} contents ({}) | Backed-up: {} ({}) | 2+ Domains: {} | Local Overlap: {} ({}) | Unbacked: {} ({})",
                        cov.total_contents,
                        human_bytes(cov.total_bytes),
                        cov.backed_up_contents,
                        human_bytes(cov.backed_up_bytes),
                        cov.backed_up_2plus_contents,
                        cov.local_overlap_contents,
                        human_bytes(cov.local_overlap_bytes),
                        cov.unbacked_contents,
                        human_bytes(cov.unbacked_bytes),
                    );
                    for seg in &cov.segments {
                        let tag = if !seg.has_backup {
                            "UNBACKED"
                        } else if seg.backup_domains >= 2 && seg.local_copy_count >= 2 {
                            "3-2-1+OVERLAP"
                        } else if seg.backup_domains >= 2 {
                            "3-2-1"
                        } else if seg.local_copy_count >= 2 {
                            "OVERLAP"
                        } else {
                            "BACKED"
                        };
                        let pct_val = if cov.total_contents > 0 {
                            (seg.content_count as f64 / cov.total_contents as f64) * 100.0
                        } else {
                            0.0
                        };
                        println!(
                            "  - [{:<13}] {:>8} contents ({:>5.1}%, {:>10})  {}",
                            tag,
                            seg.content_count,
                            pct_val,
                            human_bytes(seg.total_bytes),
                            seg.storage_ids.join(" + "),
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn summary_cache_loader_handles_hit_miss_no_cache_generation_and_save_failure() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("stats_cache_test.db");
        let db_rw = Database::create_new(&db_path).unwrap();
        let gen0 = db_rw.catalog_generation().unwrap();

        let db_ro = Database::open_read_only(&db_path).unwrap();
        let loader = SummaryCacheLoader {
            db: &db_ro,
            db_path: &db_path,
            db_gen: gen0,
            no_cache: false,
            quiet: true,
        };

        // 1. Cache miss -> computes once and caches at db_path
        let calls = Cell::new(0usize);
        let v1: String = loader
            .load_or_compute("test:key", "テスト", || {
                calls.set(calls.get() + 1);
                Ok("val-gen0".to_string())
            })
            .unwrap();
        assert_eq!(v1, "val-gen0");
        assert_eq!(calls.get(), 1);

        // 2. Cache hit -> returns cached value without invoking compute
        let v2: String = loader
            .load_or_compute("test:key", "テスト", || {
                calls.set(calls.get() + 1);
                Ok("should-not-run".to_string())
            })
            .unwrap();
        assert_eq!(v2, "val-gen0");
        assert_eq!(calls.get(), 1);

        // 3. no_cache = true -> bypasses cache and does not overwrite cached value
        let no_cache_loader = SummaryCacheLoader {
            db: &db_ro,
            db_path: &db_path,
            db_gen: gen0,
            no_cache: true,
            quiet: true,
        };
        let v3: String = no_cache_loader
            .load_or_compute("test:key", "テスト", || {
                calls.set(calls.get() + 1);
                Ok("fresh-no-cache".to_string())
            })
            .unwrap();
        assert_eq!(v3, "fresh-no-cache");
        assert_eq!(calls.get(), 2);
        assert_eq!(
            db_ro.read_summary_cache::<String>("test:key").unwrap().as_deref(),
            Some("val-gen0")
        );

        // 4. Generation bump -> old cache entry is missed; recomputed and saved under new generation
        let gen1 = db_rw.bump_catalog_generation().unwrap();
        let loader_gen1 = SummaryCacheLoader {
            db: &db_ro,
            db_path: &db_path,
            db_gen: gen1,
            no_cache: false,
            quiet: true,
        };
        let v4: String = loader_gen1
            .load_or_compute("test:key", "テスト", || {
                calls.set(calls.get() + 1);
                Ok("val-gen1".to_string())
            })
            .unwrap();
        assert_eq!(v4, "val-gen1");
        assert_eq!(calls.get(), 3);
        assert_eq!(
            db_ro.read_summary_cache::<String>("test:key").unwrap().as_deref(),
            Some("val-gen1")
        );

        // 5. Save failure (non-existent parent directory) -> best-effort ignored, computed result returned
        let bad_path = dir.path().join("missing_dir").join("cannot_open.db");
        let bad_save_loader = SummaryCacheLoader {
            db: &db_ro,
            db_path: &bad_path,
            db_gen: gen1,
            no_cache: false,
            quiet: true,
        };
        let v5: String = bad_save_loader
            .load_or_compute("test:unsaved", "テスト", || Ok("computed-despite-save-err".to_string()))
            .unwrap();
        assert_eq!(v5, "computed-despite-save-err");
    }

    #[test]
    fn stats_request_from_cli_args_maps_all_categories_and_defaults() {
        // 1. Summary (no subcommand)
        let summary = StatsRequest::from_cli_args(
            StatsArgs {
                subcommand: None,
                percent: true,
                year: Some("2025".into()),
                camera: None,
                lens: None,
                no_cache: true,
            },
            true,
        );
        assert_eq!(summary.category, StatsCategory::Summary);
        assert!(summary.common.show_percent);
        assert!(summary.common.no_cache);
        assert!(!summary.show_by_domain());
        assert!(!summary.show_by_camera());
        assert!(!summary.show_by_year());

        // 2. Storage default (no flags -> domain + format + coverage all enabled)
        let st_def = StatsRequest::from_cli_args(
            StatsArgs {
                subcommand: Some(StatsSubcommand::Storage {
                    by_domain: false,
                    by_format: false,
                    coverage: false,
                    coverage_metric: CoverageMetric::Assets,
                    export_svg: None,
                }),
                percent: false,
                year: None,
                camera: None,
                lens: None,
                no_cache: false,
            },
            false,
        );
        assert!(st_def.show_by_domain());
        assert!(st_def.show_by_format());
        assert!(st_def.show_coverage());
        assert!(!st_def.coverage_by_bytes());

        // 3. Storage specific flag (only coverage + bytes + SVG)
        let st_cov = StatsRequest::from_cli_args(
            StatsArgs {
                subcommand: Some(StatsSubcommand::Storage {
                    by_domain: false,
                    by_format: false,
                    coverage: true,
                    coverage_metric: CoverageMetric::Bytes,
                    export_svg: Some(PathBuf::from("cov.svg")),
                }),
                percent: false,
                year: None,
                camera: None,
                lens: None,
                no_cache: false,
            },
            false,
        );
        assert!(!st_cov.show_by_domain());
        assert!(!st_cov.show_by_format());
        assert!(st_cov.show_coverage());
        assert!(st_cov.coverage_by_bytes());
        assert_eq!(st_cov.export_coverage_svg(), Some(Path::new("cov.svg")));

        // 4. Gear
        let gear = StatsRequest::from_cli_args(
            StatsArgs {
                subcommand: Some(StatsSubcommand::Gear {
                    history: true,
                    cost: true,
                    split_extenders: true,
                    export_svg: Some(PathBuf::from("tl.svg")),
                    min_shots: 50,
                    exclude_camera: vec!["iPhone".into()],
                }),
                percent: true,
                year: None,
                camera: Some("R5".into()),
                lens: None,
                no_cache: false,
            },
            false,
        );
        assert!(gear.show_by_camera());
        assert!(gear.show_by_lens());
        assert!(gear.show_gear_history());
        assert!(gear.show_cost_per_shot());
        assert!(gear.split_extenders());
        assert_eq!(gear.min_shots(), 50);
        assert_eq!(gear.exclude_camera(), &["iPhone".to_string()]);
        assert_eq!(gear.export_timeline_svg(), Some(Path::new("tl.svg")));
        assert!(gear.to_db_filter().split_extenders);

        // 5. Photos default vs focal_35mm only
        let photos_def = StatsRequest::from_cli_args(
            StatsArgs {
                subcommand: Some(StatsSubcommand::Photos {
                    by_year: false,
                    focal: false,
                    focal_35mm: false,
                }),
                percent: false,
                year: None,
                camera: None,
                lens: None,
                no_cache: false,
            },
            false,
        );
        assert!(photos_def.show_by_year());
        assert!(photos_def.show_focal_dist());
        assert!(!photos_def.show_focal_35mm());

        let photos_35 = StatsRequest::from_cli_args(
            StatsArgs {
                subcommand: Some(StatsSubcommand::Photos {
                    by_year: false,
                    focal: false,
                    focal_35mm: true,
                }),
                percent: false,
                year: None,
                camera: None,
                lens: None,
                no_cache: false,
            },
            false,
        );
        assert!(!photos_35.show_by_year());
        assert!(!photos_35.show_focal_dist());
        assert!(photos_35.show_focal_35mm());
    }
}



