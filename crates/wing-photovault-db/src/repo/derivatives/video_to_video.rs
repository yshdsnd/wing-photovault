use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use super::classify::{is_valid_captured_at, primary_path, AssetBrief};
use super::matching::{
    derivative_stem_matches, has_conflicting_camera_frame_stems, is_derivative_like_path,
    stems_related_bidirectional,
};
use super::report::{record_ambiguous, record_match, EvidenceEvaluation, PlanContext};
use crate::model::{DerivativeConfidence, DerivativeLinkReport};
use crate::repo::{dir_key, opt_eq_ci_if_both, opt_serial_eq_if_both};

fn video_container_rank(a: &AssetBrief) -> u8 {
    if a.files
        .iter()
        .any(|f| matches!(f.format.as_str(), "mov" | "avi"))
    {
        0
    } else if a.files.iter().any(|f| f.format == "mp4") {
        1
    } else {
        2
    }
}

fn video_anchor_cmp(a: &AssetBrief, b: &AssetBrief) -> Ordering {
    let a_deriv = is_derivative_like_path(&primary_path(a));
    let b_deriv = is_derivative_like_path(&primary_path(b));
    let a_max_sz = a.files.iter().map(|f| f.byte_size).max().unwrap_or(0);
    let b_max_sz = b.files.iter().map(|f| f.byte_size).max().unwrap_or(0);
    b.has_curation
        .cmp(&a.has_curation)
        .then_with(|| a_deriv.cmp(&b_deriv))
        .then_with(|| video_container_rank(a).cmp(&video_container_rank(b)))
        .then_with(|| b.pixel_area.cmp(&a.pixel_area))
        .then_with(|| b_max_sz.cmp(&a_max_sz))
        .then_with(|| a.asset_id.cmp(&b.asset_id))
}

fn opt_duration_compatible_if_both(a: Option<i64>, b: Option<i64>) -> bool {
    match (a, b) {
        (Some(da), Some(db)) if da > 0 && db > 0 => {
            let tol = ((da.max(db) as u64) / 20).max(2_000);
            da.abs_diff(db) <= tol
        }
        _ => true,
    }
}

fn is_video_compatible(cand: &AssetBrief, anc: &AssetBrief) -> bool {
    opt_eq_ci_if_both(&cand.camera_model, &anc.camera_model)
        && opt_serial_eq_if_both(&cand.camera_serial, &anc.camera_serial)
        && opt_duration_compatible_if_both(cand.duration_ms, anc.duration_ms)
        && !has_conflicting_camera_frame_stems(
            cand.files.iter().map(|f| f.file_stem.as_str()),
            anc.files.iter().map(|f| f.file_stem.as_str()),
        )
}

fn shares_dir(a: &AssetBrief, b: &AssetBrief) -> bool {
    a.files.iter().any(|af| {
        let ad = dir_key(&af.rel_path);
        b.files.iter().any(|bf| dir_key(&bf.rel_path) == ad)
    })
}

fn evaluate_video_evidence(
    cand: &AssetBrief,
    target: &AssetBrief,
    reason: &str,
) -> EvidenceEvaluation {
    let is_wpv = reason == "video_to_video:wpv_asset_id";
    let ts_matched = is_valid_captured_at(&cand.captured_at)
        && is_valid_captured_at(&target.captured_at)
        && cand.captured_at == target.captured_at;
    let same_dir = shares_dir(cand, target);
    let serial_matched = cand.camera_serial.is_some() && target.camera_serial.is_some();
    let model_matched = cand.camera_model.is_some() && target.camera_model.is_some();
    let duration_matched = matches!(
        (cand.duration_ms, target.duration_ms),
        (Some(a), Some(b)) if a > 0 && b > 0
    );
    let stem_matched = stems_related_bidirectional(cand, target);
    let fmt_upgrade = video_container_rank(target) < video_container_rank(cand);

    let mut matched = Vec::new();
    if is_wpv {
        matched.push("wpv_id".to_string());
    }
    if ts_matched {
        matched.push("ts".to_string());
    }
    if same_dir {
        matched.push("same_dir".to_string());
    }
    if serial_matched {
        matched.push("serial".to_string());
    }
    if model_matched {
        matched.push("model".to_string());
    }
    if duration_matched {
        matched.push("duration".to_string());
    }
    if stem_matched {
        matched.push("stem".to_string());
    }
    if fmt_upgrade {
        matched.push("fmt".to_string());
    }

    let mut missing = Vec::new();
    if !ts_matched {
        missing.push("no-ts".to_string());
    }
    if !duration_matched {
        missing.push("no-duration".to_string());
    }
    if !model_matched {
        missing.push("no-model".to_string());
    }

    let confidence = if is_wpv
        || serial_matched
        || (ts_matched && stem_matched && (model_matched || duration_matched || same_dir))
    {
        DerivativeConfidence::High
    } else if (same_dir && stem_matched && (duration_matched || model_matched || fmt_upgrade))
        || (ts_matched && stem_matched)
    {
        DerivativeConfidence::Medium
    } else {
        DerivativeConfidence::Low
    };

    let evidence = if missing.is_empty() {
        format!("v2v:{}", matched.join("+"))
    } else {
        format!("v2v:{} ({})", matched.join("+"), missing.join(","))
    };
    EvidenceEvaluation {
        confidence,
        evidence,
        matched_signals: matched,
        missing_signals: missing,
    }
}

fn record_video_match(
    report: &mut DerivativeLinkReport,
    ctx: &PlanContext<'_>,
    cand: &AssetBrief,
    target: &AssetBrief,
    reason: &str,
    absorbed_set: &mut HashSet<i64>,
) {
    let eval = evaluate_video_evidence(cand, target, reason);
    let display_ts = if is_valid_captured_at(&cand.captured_at) {
        cand.captured_at.clone()
    } else {
        target.captured_at.clone()
    };
    if record_match(report, ctx, cand, target, display_ts, reason, eval) {
        absorbed_set.insert(cand.asset_id);
    }
}

/// Phase 3: Match Video-only -> Video-only derivatives (e.g. transcoded `.mp4` -> original `.MOV`/`.AVI`).
pub(super) fn plan_video_to_video(
    video_only: &mut [AssetBrief],
    ctx: &PlanContext<'_>,
    report: &mut DerivativeLinkReport,
) {
    video_only.sort_by_key(|a| a.asset_id);
    report.scanned_video_assets = video_only.iter().filter(|v| ctx.in_path_scope(v)).count() as u64;

    let mut video_absorbed: HashSet<i64> = HashSet::new();

    // Priority 0: Exact WPV_<ASSETID> prefix embedded by `find --copy-to --unique-names`
    let video_by_id: HashMap<i64, &AssetBrief> =
        video_only.iter().map(|v| (v.asset_id, v)).collect();
    for cand in video_only.iter() {
        if video_absorbed.contains(&cand.asset_id) || !ctx.in_path_scope(cand) {
            continue;
        }
        let wpv_target = cand
            .files
            .iter()
            .find_map(|vf| {
                wing_photovault_core::copy::parse_wpv_asset_id_from_name(&vf.file_stem)
            })
            .and_then(|aid| {
                if aid == cand.asset_id || video_absorbed.contains(&aid) {
                    None
                } else {
                    video_by_id.get(&aid).copied()
                }
            })
            .filter(|anc| is_video_compatible(cand, anc));
        if let Some(target) = wpv_target {
            if ctx.in_video_date_scope(cand, Some(target)) {
                record_video_match(
                    report,
                    ctx,
                    cand,
                    target,
                    "video_to_video:wpv_asset_id",
                    &mut video_absorbed,
                );
            }
        }
    }

    // Priority 1: Exact captured_at + stem match (cross-directory & cross-storage)
    let mut vid_by_ts: HashMap<String, Vec<&AssetBrief>> = HashMap::new();
    for v in video_only.iter() {
        if !video_absorbed.contains(&v.asset_id) && is_valid_captured_at(&v.captured_at) {
            vid_by_ts.entry(v.captured_at.clone()).or_default().push(v);
        }
    }
    let mut vid_ts_keys: Vec<String> = vid_by_ts.keys().cloned().collect();
    vid_ts_keys.sort();

    for ts in vid_ts_keys {
        let grp = &vid_by_ts[&ts];
        if grp.len() < 2 {
            continue;
        }
        let mut ordered = grp.clone();
        ordered.sort_by(|a, b| video_anchor_cmp(a, b));

        for idx in 1..ordered.len() {
            let cand = ordered[idx];
            if video_absorbed.contains(&cand.asset_id) || !ctx.in_path_scope(cand) {
                continue;
            }
            let anchors: Vec<&AssetBrief> = ordered[..idx]
                .iter()
                .copied()
                .filter(|anc| !video_absorbed.contains(&anc.asset_id))
                .filter(|anc| is_video_compatible(cand, anc))
                .filter(|anc| stems_related_bidirectional(cand, anc))
                .collect();
            if anchors.len() == 1 {
                let target = anchors[0];
                if ctx.in_video_date_scope(cand, Some(target)) {
                    record_video_match(
                        report,
                        ctx,
                        cand,
                        target,
                        "video_to_video:timestamp+stem",
                        &mut video_absorbed,
                    );
                }
            } else if anchors.len() > 1 && ctx.in_video_date_scope(cand, None) {
                record_ambiguous(report, cand, cand.captured_at.clone(), &anchors);
            }
        }
    }

    // Priority 2: Same directory + stem match (handles transcoded `.mp4` with stripped/shifted `captured_at`)
    let mut vid_by_dir: HashMap<String, Vec<&AssetBrief>> = HashMap::new();
    for v in video_only.iter() {
        if video_absorbed.contains(&v.asset_id) {
            continue;
        }
        let mut seen_dirs: HashSet<String> = HashSet::new();
        for f in &v.files {
            let dk = dir_key(&f.rel_path);
            if seen_dirs.insert(dk.clone()) {
                vid_by_dir.entry(dk).or_default().push(v);
            }
        }
    }
    let mut vid_dir_keys: Vec<String> = vid_by_dir.keys().cloned().collect();
    vid_dir_keys.sort();

    for dk in vid_dir_keys {
        let grp = &vid_by_dir[&dk];
        if grp.len() < 2 {
            continue;
        }
        let mut ordered = grp.clone();
        ordered.sort_by(|a, b| video_anchor_cmp(a, b));

        for idx in 1..ordered.len() {
            let cand = ordered[idx];
            if video_absorbed.contains(&cand.asset_id) || !ctx.in_path_scope(cand) {
                continue;
            }
            let anchors: Vec<&AssetBrief> = ordered[..idx]
                .iter()
                .copied()
                .filter(|anc| !video_absorbed.contains(&anc.asset_id))
                .filter(|anc| is_video_compatible(cand, anc))
                .filter(|anc| stems_related_bidirectional(cand, anc))
                .filter(|anc| {
                    let fmt_upgrade = video_container_rank(anc) < video_container_rank(cand);
                    let deriv_path = is_derivative_like_path(&primary_path(cand));
                    let suffixed_stem = cand.files.iter().any(|cf| {
                        anc.files.iter().any(|af| {
                            !cf.file_stem.eq_ignore_ascii_case(&af.file_stem)
                                && derivative_stem_matches(&cf.file_stem, &af.file_stem)
                        })
                    });
                    fmt_upgrade || deriv_path || suffixed_stem
                })
                .collect();
            if anchors.len() == 1 {
                let target = anchors[0];
                if ctx.in_video_date_scope(cand, Some(target)) {
                    record_video_match(
                        report,
                        ctx,
                        cand,
                        target,
                        "video_to_video:same_dir+stem",
                        &mut video_absorbed,
                    );
                }
            } else if anchors.len() > 1 && ctx.in_video_date_scope(cand, anchors.first().copied()) {
                let captured_at = if is_valid_captured_at(&cand.captured_at) {
                    cand.captured_at.clone()
                } else {
                    anchors[0].captured_at.clone()
                };
                record_ambiguous(report, cand, captured_at, &anchors);
            }
        }
    }
}
