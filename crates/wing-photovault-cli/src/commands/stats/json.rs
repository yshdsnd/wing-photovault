use std::collections::HashMap;

use anyhow::Result;
use serde::Serialize;
use wing_photovault_core::config::StatsConfig;
use wing_photovault_db::{
    BucketCount, FocalDistributionReport, GearHistoryReport, GearTimelineRow, StatsReport,
    StorageCoverageReport, StorageStatsRow, YearStatsRow,
};

use super::metrics::{
    calc_backup_percent, calc_cost_per_shot, calc_percent, resolve_currency, round_pct2,
};
use super::request::StatsRequest;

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
    by_backup_domain: &'a [BucketCount],
    #[serde(skip_serializing_if = "Option::is_none")]
    currency: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    split_extenders: Option<bool>,
    by_format: Vec<FormatBucketJson<'a>>,
    by_camera: Vec<AssetBucketJson<'a>>,
    by_lens: Vec<AssetBucketJson<'a>>,
    by_storage: &'a [StorageStatsRow],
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

pub(super) struct StatsJsonPayload<'a> {
    pub(super) report: &'a StatsReport,
    pub(super) by_year: Option<&'a [YearStatsRow]>,
    pub(super) gear_history: Option<&'a GearHistoryReport>,
    pub(super) focal_dist: Option<&'a FocalDistributionReport>,
    pub(super) coverage: Option<&'a StorageCoverageReport>,
    pub(super) timeline_svg_path: Option<&'a str>,
    pub(super) coverage_svg_path: Option<&'a str>,
    pub(super) stats_cfg: &'a StatsConfig,
    pub(super) req: &'a StatsRequest,
}

fn build_asset_buckets_json<'a>(
    buckets: &'a [BucketCount],
    total_assets: i64,
    show_percent: bool,
    show_cost: bool,
    prices: &HashMap<String, f64>,
) -> Vec<AssetBucketJson<'a>> {
    buckets
        .iter()
        .map(|b| {
            let price = show_cost.then(|| prices.get(&b.label).copied()).flatten();
            AssetBucketJson {
                label: &b.label,
                count: b.count,
                percent: show_percent.then(|| round_pct2(calc_percent(b.count, total_assets))),
                purchase_price: price,
                cost_per_shot: calc_cost_per_shot(price, b.count).map(round_pct2),
            }
        })
        .collect()
}

fn build_gear_timeline_json<'a>(
    rows: &'a [GearTimelineRow],
    total_assets: i64,
    show_percent: bool,
    show_cost: bool,
    prices: &HashMap<String, f64>,
) -> Vec<GearTimelineJson<'a>> {
    rows.iter()
        .map(|row| {
            let price = show_cost.then(|| prices.get(&row.name).copied()).flatten();
            GearTimelineJson {
                name: &row.name,
                assets: row.assets,
                percent: show_percent.then(|| round_pct2(calc_percent(row.assets, total_assets))),
                active_days: row.active_days,
                first_captured: row.first_captured.as_deref(),
                last_captured: row.last_captured.as_deref(),
                top_partner: row.top_partner.as_deref(),
                purchase_price: price,
                cost_per_shot: calc_cost_per_shot(price, row.assets).map(round_pct2),
            }
        })
        .collect()
}

pub(super) fn build_stats_json_value(payload: &StatsJsonPayload<'_>) -> Result<serde_json::Value> {
    let show_percent = payload.req.common.show_percent;
    let show_cost = payload.req.show_cost_per_shot();
    let split_extenders = payload.req.split_extenders();

    if !show_percent
        && !show_cost
        && !split_extenders
        && payload.by_year.is_none()
        && payload.gear_history.is_none()
        && payload.focal_dist.is_none()
        && payload.timeline_svg_path.is_none()
        && payload.coverage.is_none()
        && payload.coverage_svg_path.is_none()
    {
        return Ok(serde_json::to_value(payload.report)?);
    }

    let report = payload.report;
    let currency = resolve_currency(payload.stats_cfg);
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
                count_percent: show_percent
                    .then(|| round_pct2(calc_percent(b.count, report.total_present_files))),
                total_bytes: b.total_bytes,
                bytes_percent: show_percent
                    .then(|| round_pct2(calc_percent(b.total_bytes, report.total_present_bytes))),
            })
            .collect(),
        by_camera: build_asset_buckets_json(
            &report.by_camera,
            report.total_assets,
            show_percent,
            show_cost,
            &payload.stats_cfg.camera_prices,
        ),
        by_lens: build_asset_buckets_json(
            &report.by_lens,
            report.total_assets,
            show_percent,
            show_cost,
            &payload.stats_cfg.lens_prices,
        ),
        by_storage: &report.by_storage,
        by_year: payload.by_year.map(|list| {
            list.iter()
                .map(|y| YearStatsJson {
                    year: &y.year,
                    assets: y.assets,
                    percent: show_percent
                        .then(|| round_pct2(calc_percent(y.assets, report.total_assets))),
                    active_days: y.active_days,
                    top_camera: y.top_camera.as_deref(),
                    top_lens: y.top_lens.as_deref(),
                })
                .collect()
        }),
        gear_history: payload.gear_history.map(|gh| GearHistoryJson {
            cameras: build_gear_timeline_json(
                &gh.cameras,
                report.total_assets,
                show_percent,
                show_cost,
                &payload.stats_cfg.camera_prices,
            ),
            lenses: build_gear_timeline_json(
                &gh.lenses,
                report.total_assets,
                show_percent,
                show_cost,
                &payload.stats_cfg.lens_prices,
            ),
        }),
        focal_distribution: payload.focal_dist,
        timeline_svg_path: payload.timeline_svg_path,
        storage_coverage: payload.coverage,
        coverage_svg_path: payload.coverage_svg_path,
    };
    Ok(serde_json::to_value(enriched)?)
}

pub(super) fn emit_stats_json(payload: &StatsJsonPayload<'_>) -> Result<()> {
    let val = build_stats_json_value(payload)?;
    crate::common::print_json(&val)
}
