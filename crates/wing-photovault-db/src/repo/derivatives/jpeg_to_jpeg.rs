use std::collections::{HashMap, HashSet};

use super::classify::{primary_path, AssetBrief, ClassifiedCandidates};
use super::matching::{is_compatible, is_derivative_like_path, stems_related_bidirectional};
use super::report::{evaluate_photo_evidence, record_match, PlanContext};
use crate::model::DerivativeLinkReport;

/// Phase 2: Match remaining JPEG-only assets against higher-ranked JPEG-only anchors
/// sharing `captured_at`, compatibility, and related stems.
pub(super) fn plan_jpeg_to_jpeg(
    candidates: &ClassifiedCandidates,
    handled_ids: &HashSet<i64>,
    ctx: &PlanContext<'_>,
    report: &mut DerivativeLinkReport,
) {
    let mut rem_by_ts: HashMap<String, Vec<&AssetBrief>> = HashMap::new();
    for j in &candidates.jpg_only {
        if !handled_ids.contains(&j.asset_id) && !j.has_raw {
            rem_by_ts.entry(j.captured_at.clone()).or_default().push(j);
        }
    }
    let mut ts_keys: Vec<String> = rem_by_ts.keys().cloned().collect();
    ts_keys.sort();

    for ts in ts_keys {
        let grp = &rem_by_ts[&ts];
        if grp.len() < 2 {
            continue;
        }
        let mut ordered = grp.clone();
        ordered.sort_by(|a, b| {
            let a_deriv = is_derivative_like_path(&primary_path(a));
            let b_deriv = is_derivative_like_path(&primary_path(b));
            let a_max_sz = a.files.iter().map(|f| f.byte_size).max().unwrap_or(0);
            let b_max_sz = b.files.iter().map(|f| f.byte_size).max().unwrap_or(0);
            b.has_curation
                .cmp(&a.has_curation)
                .then_with(|| a_deriv.cmp(&b_deriv))
                .then_with(|| b.pixel_area.cmp(&a.pixel_area))
                .then_with(|| b_max_sz.cmp(&a_max_sz))
                .then_with(|| a.asset_id.cmp(&b.asset_id))
        });

        // Each remaining asset looks for an unambiguous higher-ranked stem-related anchor
        let mut absorbed: HashSet<i64> = HashSet::new();
        for idx in 1..ordered.len() {
            let cand = ordered[idx];
            if !ctx.in_storage_scope(cand) {
                continue;
            }
            let anchors: Vec<&AssetBrief> = ordered[..idx]
                .iter()
                .copied()
                .filter(|anc| !absorbed.contains(&anc.asset_id))
                .filter(|anc| is_compatible(cand, anc))
                .filter(|anc| stems_related_bidirectional(cand, anc))
                .collect();
            if anchors.len() == 1 {
                let target = anchors[0];
                let reason = "jpeg_to_jpeg:timestamp+stem";
                let eval = evaluate_photo_evidence(cand, target, reason);
                if record_match(
                    report,
                    ctx,
                    cand,
                    target,
                    cand.captured_at.clone(),
                    reason,
                    eval,
                ) {
                    absorbed.insert(cand.asset_id);
                }
            }
        }
    }
}
