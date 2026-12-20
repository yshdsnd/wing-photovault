use std::path::Path;

use anyhow::{Context, Result};
use wing_photovault_core::coverage_svg::{
    render_coverage_svg, CoverageSvgInput, CoverageSvgMetric, CoverageSvgSegment,
    CoverageSvgStorage,
};
use wing_photovault_core::timeline_svg::{
    render_timeline_svg, AnnualBar, TimelineBar, TimelineSvgInput,
};
use wing_photovault_db::{GearHistoryReport, StatsReport, StorageCoverageReport, YearStatsRow};

use crate::common::human_bytes;

use super::metrics::is_extender_label;
use super::request::StatsRequest;

fn write_svg_file(path: &Path, content: &str, error_context: Option<&str>) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let write_res = std::fs::write(path, content);
    match error_context {
        Some(ctx) => write_res.with_context(|| format!("{ctx}: {}", path.display())),
        None => Ok(write_res?),
    }
}

pub(super) fn build_coverage_svg_input(
    cov: &StorageCoverageReport,
    coverage_by_bytes: bool,
) -> CoverageSvgInput {
    let metric = if coverage_by_bytes {
        CoverageSvgMetric::Bytes
    } else {
        CoverageSvgMetric::Count
    };
    CoverageSvgInput {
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
    }
}

pub(super) fn export_coverage_svg(
    cov_svg_path: &Path,
    cov: &StorageCoverageReport,
    coverage_by_bytes: bool,
) -> Result<String> {
    let svg_input = build_coverage_svg_input(cov, coverage_by_bytes);
    let svg_content = render_coverage_svg(&svg_input);
    write_svg_file(
        cov_svg_path,
        &svg_content,
        Some("failed to write coverage SVG"),
    )?;
    let path_str = cov_svg_path.to_string_lossy().into_owned();
    eprintln!(
        "Exported storage coverage SVG ({}): {} ({} storages, {} segments)",
        svg_input.metric.label_ja(),
        path_str,
        cov.storages.len(),
        cov.segments.len()
    );
    Ok(path_str)
}

pub(super) fn build_timeline_svg_input(
    report: &StatsReport,
    gh: &GearHistoryReport,
    by_year: &[YearStatsRow],
    req: &StatsRequest,
) -> TimelineSvgInput {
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

    let annual: Vec<AnnualBar> = by_year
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
        if req.split_extenders() {
            "  |  --split-extenders"
        } else {
            ""
        }
    );

    TimelineSvgInput {
        title,
        subtitle,
        cameras,
        lenses,
        extenders,
        annual,
    }
}

pub(super) fn export_timeline_svg(
    svg_path: &Path,
    report: &StatsReport,
    gh: &GearHistoryReport,
    by_year: &[YearStatsRow],
    req: &StatsRequest,
) -> Result<String> {
    let input = build_timeline_svg_input(report, gh, by_year, req);
    let svg = render_timeline_svg(&input);
    write_svg_file(svg_path, &svg, None)?;
    let path_str = svg_path.to_string_lossy().into_owned();
    eprintln!("Exported SVG timeline -> {}", svg_path.display());
    Ok(path_str)
}
