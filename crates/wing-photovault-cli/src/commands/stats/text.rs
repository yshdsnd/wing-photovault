use std::collections::HashMap;
use std::fmt::Write as _;

use wing_photovault_core::config::StatsConfig;
use wing_photovault_db::{
    BucketCount, FocalBucketRow, FocalDistributionReport, FocalExactRow, GearHistoryReport,
    GearTimelineRow, StatsReport, StorageCoverageReport, YearStatsRow,
};

use crate::common::human_bytes;

use super::metrics::{
    calc_backup_percent, calc_cost_per_shot, calc_percent, format_cost_per_shot, resolve_currency,
};
use super::request::StatsRequest;

fn write_summary_header(out: &mut String, report: &StatsReport, req: &StatsRequest) {
    let show_percent = req.common.show_percent;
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
}

fn write_backup_domains(
    out: &mut String,
    report: &StatsReport,
    show_percent: bool,
    show_domain: bool,
) {
    if report.by_backup_domain.len() < 2 && report.backed_up_2plus_domains <= 0 {
        return;
    }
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

fn write_formats(out: &mut String, report: &StatsReport, show_percent: bool) {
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

struct GearDisplayCtx<'a> {
    total_assets: i64,
    show_percent: bool,
    show_cost: bool,
    prices: &'a HashMap<String, f64>,
    currency: &'a str,
}

fn write_gear_buckets(
    out: &mut String,
    heading: &str,
    buckets: &[BucketCount],
    ctx: &GearDisplayCtx<'_>,
) {
    let _ = writeln!(out, "\n{heading}");
    for b in buckets {
        let pct_col = if ctx.show_percent {
            format!("  ({:>6.2}%)", calc_percent(b.count, ctx.total_assets))
        } else {
            String::new()
        };
        let cost_col = if ctx.show_cost {
            calc_cost_per_shot(ctx.prices.get(&b.label).copied(), b.count)
                .map(|c| format!("  [{}]", format_cost_per_shot(c, ctx.currency)))
                .unwrap_or_default()
        } else {
            String::new()
        };
        let _ = writeln!(out, "  - {:<32} {:>8}{}{}", b.label, b.count, pct_col, cost_col);
    }
}

fn write_by_year(out: &mut String, years: &[YearStatsRow], total_assets: i64, show_percent: bool) {
    let _ = writeln!(out, "\nBy Year (Assets):");
    for y in years {
        let pct_col = if show_percent {
            format!(" ({:>6.2}%)", calc_percent(y.assets, total_assets))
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

fn write_gear_timeline_section(
    out: &mut String,
    heading: &str,
    rows: &[GearTimelineRow],
    name_width: usize,
    partner_key: &str,
    ctx: &GearDisplayCtx<'_>,
) {
    let _ = writeln!(out, "\n{heading}");
    for r in rows {
        let span = format!(
            "{} .. {}",
            r.first_captured.as_deref().unwrap_or("----------"),
            r.last_captured.as_deref().unwrap_or("----------")
        );
        let pct_col = if ctx.show_percent {
            format!(" ({:>6.2}%)", calc_percent(r.assets, ctx.total_assets))
        } else {
            String::new()
        };
        let cost_col = if ctx.show_cost {
            calc_cost_per_shot(ctx.prices.get(&r.name).copied(), r.assets)
                .map(|cost| format!("  [{}]", format_cost_per_shot(cost, ctx.currency)))
                .unwrap_or_default()
        } else {
            String::new()
        };
        let partner = r.top_partner.as_deref().unwrap_or("-");
        let _ = writeln!(
            out,
            "  - {:<width$}  {}  {:>8}{}  ({:>4} days)  {}={}{}",
            r.name,
            span,
            r.assets,
            pct_col,
            r.active_days,
            partner_key,
            partner,
            cost_col,
            width = name_width
        );
    }
}

fn collect_priced_items<'a>(
    kind: &'static str,
    buckets: &'a [BucketCount],
    prices: &HashMap<String, f64>,
    out: &mut Vec<(&'static str, &'a str, f64, i64, f64)>,
) {
    for b in buckets {
        if let Some(&price) = prices.get(&b.label) {
            if let Some(cps) = calc_cost_per_shot(Some(price), b.count) {
                out.push((kind, &b.label, price, b.count, cps));
            }
        }
    }
}

fn write_cost_per_shot_summary(
    out: &mut String,
    report: &StatsReport,
    stats_cfg: &StatsConfig,
    currency: &str,
) {
    let mut priced_items: Vec<(&'static str, &str, f64, i64, f64)> = Vec::new();
    collect_priced_items(
        "camera",
        &report.by_camera,
        &stats_cfg.camera_prices,
        &mut priced_items,
    );
    collect_priced_items(
        "lens",
        &report.by_lens,
        &stats_cfg.lens_prices,
        &mut priced_items,
    );
    let _ = writeln!(out, "\nCost Per Shot Summary ({currency}):");
    if priced_items.is_empty() {
        let _ = writeln!(
            out,
            "  (no matching gear prices configured in [stats.camera_prices] / [stats.lens_prices])"
        );
        return;
    }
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

fn write_focal_histogram(
    out: &mut String,
    buckets: &[FocalBucketRow],
    total: i64,
    show_percent: bool,
) {
    let max_bucket = buckets.iter().map(|b| b.count).max().unwrap_or(0).max(1);
    for b in buckets {
        if b.count == 0 {
            continue;
        }
        let bar_len = ((b.count as f64 / max_bucket as f64) * 28.0).round() as usize;
        let bar = "#".repeat(bar_len.max(1));
        let pct_col = if show_percent {
            format!(" ({:>6.2}%)", calc_percent(b.count, total))
        } else {
            String::new()
        };
        let _ = writeln!(out, "  - {:<10} {:>8}{}  {}", b.label, b.count, pct_col, bar);
    }
}

fn write_top_exact_focals(
    out: &mut String,
    heading: &str,
    rows: &[FocalExactRow],
    unit_suffix: &str,
    total: i64,
    show_percent: bool,
) {
    if rows.is_empty() {
        return;
    }
    let _ = writeln!(out, "\n{heading}");
    for e in rows {
        let pct_col = if show_percent {
            format!(" ({:>6.2}%)", calc_percent(e.count, total))
        } else {
            String::new()
        };
        let _ = writeln!(
            out,
            "  - {:>4}{unit_suffix}{:>8}{}",
            e.focal_mm, e.count, pct_col
        );
    }
}

fn write_focal_distribution(
    out: &mut String,
    fd: &FocalDistributionReport,
    req: &StatsRequest,
    show_percent: bool,
) {
    if req.show_focal_dist() {
        let _ = writeln!(
            out,
            "\nFocal Length Distribution (Actual mm, Assets with EXIF focal length: {}):",
            fd.total_with_focal
        );
        if let (Some(mn), Some(mx), Some(avg)) = (fd.min_mm, fd.max_mm, fd.avg_mm) {
            let _ = writeln!(out, "  Range: {mn:.0}mm .. {mx:.0}mm  (avg: {avg:.1}mm)");
        }
        write_focal_histogram(out, &fd.buckets, fd.total_with_focal, show_percent);
        write_top_exact_focals(
            out,
            "Top Exact Focal Lengths (rounded mm):",
            &fd.top_exact_mm,
            "mm     ",
            fd.total_with_focal,
            show_percent,
        );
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
            write_focal_histogram(out, &eq.buckets, eq.resolved_count, show_percent);
            write_top_exact_focals(
                out,
                "Top Exact 35mm-Equivalent Focal Lengths (rounded mm):",
                &eq.top_exact_mm,
                "mm eq  ",
                eq.resolved_count,
                show_percent,
            );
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

pub(crate) fn format_stats_text(
    report: &StatsReport,
    by_year: Option<&[YearStatsRow]>,
    gear_history: Option<&GearHistoryReport>,
    focal_dist: Option<&FocalDistributionReport>,
    stats_cfg: &StatsConfig,
    req: &StatsRequest,
) -> String {
    let show_percent = req.common.show_percent;
    let show_cost = req.show_cost_per_shot();
    let currency = resolve_currency(stats_cfg);

    let mut out = String::new();
    write_summary_header(&mut out, report, req);
    write_backup_domains(&mut out, report, show_percent, req.show_by_domain());

    if req.show_by_format() {
        write_formats(&mut out, report, show_percent);
    }

    let camera_ctx = GearDisplayCtx {
        total_assets: report.total_assets,
        show_percent,
        show_cost,
        prices: &stats_cfg.camera_prices,
        currency,
    };
    let lens_ctx = GearDisplayCtx {
        total_assets: report.total_assets,
        show_percent,
        show_cost,
        prices: &stats_cfg.lens_prices,
        currency,
    };

    if req.show_by_camera() {
        write_gear_buckets(&mut out, "By Camera (Assets):", &report.by_camera, &camera_ctx);
    }

    if req.show_by_lens() {
        let heading = if req.split_extenders() {
            "By Lens (Assets, split extenders):"
        } else {
            "By Lens (Assets):"
        };
        write_gear_buckets(&mut out, heading, &report.by_lens, &lens_ctx);
    }

    if let Some(years) = by_year {
        write_by_year(&mut out, years, report.total_assets, show_percent);
    }

    if let Some(gh) = gear_history {
        write_gear_timeline_section(
            &mut out,
            "Camera Timeline (by first capture):",
            &gh.cameras,
            26,
            "top_lens",
            &camera_ctx,
        );
        let lens_heading = if req.split_extenders() {
            "Lens Timeline (by first capture, split extenders):"
        } else {
            "Lens Timeline (by first capture):"
        };
        write_gear_timeline_section(
            &mut out,
            lens_heading,
            &gh.lenses,
            44,
            "top_camera",
            &lens_ctx,
        );
    }

    if show_cost {
        write_cost_per_shot_summary(&mut out, report, stats_cfg, currency);
    }

    if let Some(fd) = focal_dist {
        write_focal_distribution(&mut out, fd, req, show_percent);
    }

    out
}

pub(super) fn format_coverage_text(cov: &StorageCoverageReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "\nStorage Coverage & Overlap Matrix:");
    let _ = writeln!(
        out,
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
        let _ = writeln!(
            out,
            "  - [{:<13}] {:>8} contents ({:>5.1}%, {:>10})  {}",
            tag,
            seg.content_count,
            pct_val,
            human_bytes(seg.total_bytes),
            seg.storage_ids.join(" + "),
        );
    }
    out
}
