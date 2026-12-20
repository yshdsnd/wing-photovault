use std::collections::HashSet;

use super::classify::{AssetBrief, ClassifiedCandidates};
use super::matching::{derivative_stem_matches, is_compatible};
use super::report::{evaluate_photo_evidence, record_ambiguous, record_match, PlanContext};
use crate::model::DerivativeLinkReport;
use crate::repo::normalize_subsec;

/// Phase 1: Match JPEG-only (and derivative DNG) assets against RAW-backed original assets.
///
/// Returns the set of candidate `asset_id`s that matched a RAW target (including those
/// subsequently filtered out by confidence/evidence, preserving exclusion from Phase 2).
pub(super) fn plan_raw_to_jpeg(
    candidates: &ClassifiedCandidates,
    ctx: &PlanContext<'_>,
    report: &mut DerivativeLinkReport,
) -> HashSet<i64> {
    let mut handled_ids: HashSet<i64> = HashSet::new();

    for j in &candidates.jpg_only {
        if !ctx.in_storage_scope(j) {
            continue;
        }
        let Some(raw_cands) = candidates.raw_by_ts.get(&j.captured_at) else {
            continue;
        };
        let compat: Vec<&AssetBrief> = raw_cands
            .iter()
            .filter(|r| r.asset_id != j.asset_id && is_compatible(j, r))
            .collect();
        if compat.is_empty() {
            continue;
        }

        let stem_hits: Vec<&AssetBrief> = compat
            .iter()
            .copied()
            .filter(|r| {
                j.files.iter().any(|jf| {
                    r.files
                        .iter()
                        .any(|rf| derivative_stem_matches(&jf.file_stem, &rf.file_stem))
                })
            })
            .collect();

        let j_sub_norm = normalize_subsec(j.captured_subsec.as_deref());
        let subsec_hits: Vec<&AssetBrief> = if let Some(js) = j_sub_norm.as_deref() {
            compat
                .iter()
                .copied()
                .filter(|r| normalize_subsec(r.captured_subsec.as_deref()).as_deref() == Some(js))
                .collect()
        } else {
            Vec::new()
        };

        // Priority 0: Exact WPV_<ASSETID> prefix embedded by `find --copy-to --unique-names`
        let wpv_hit: Option<&AssetBrief> = j
            .files
            .iter()
            .find_map(|jf| wing_photovault_core::copy::parse_wpv_asset_id_from_name(&jf.file_stem))
            .and_then(|aid| {
                if aid == j.asset_id {
                    None
                } else {
                    compat.iter().copied().find(|r| r.asset_id == aid)
                }
            });

        let chosen: Option<(&AssetBrief, &'static str)> = if let Some(target) = wpv_hit {
            Some((target, "wpv_asset_id"))
        } else if stem_hits.len() == 1 {
            Some((stem_hits[0], "timestamp+stem"))
        } else if subsec_hits.len() == 1 {
            Some((subsec_hits[0], "timestamp+subsec"))
        } else if compat.len() == 1 {
            Some((compat[0], "timestamp_unique"))
        } else {
            let exp_hits: Vec<&AssetBrief> = compat
                .iter()
                .copied()
                .filter(|r| {
                    j.focal_length_mm.is_some()
                        && r.focal_length_mm == j.focal_length_mm
                        && j.f_number.is_some()
                        && r.f_number == j.f_number
                        && j.shutter_speed_str.is_some()
                        && r.shutter_speed_str == j.shutter_speed_str
                        && j.iso.is_some()
                        && r.iso == j.iso
                })
                .collect();
            if exp_hits.len() == 1 {
                Some((exp_hits[0], "timestamp+exposure"))
            } else {
                None
            }
        };

        match chosen {
            Some((target, reason)) => {
                handled_ids.insert(j.asset_id);
                let eval = evaluate_photo_evidence(j, target, reason);
                record_match(
                    report,
                    ctx,
                    j,
                    target,
                    j.captured_at.clone(),
                    reason,
                    eval,
                );
            }
            None => {
                record_ambiguous(report, j, j.captured_at.clone(), &compat);
            }
        }
    }

    handled_ids
}
