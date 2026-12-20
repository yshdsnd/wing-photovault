use super::classify::{is_valid_captured_at, primary_path, AssetBrief};
use super::matching::derivative_stem_matches;
use crate::error::DbResult;
use crate::model::{
    DerivativeAmbiguousRow, DerivativeConfidence, DerivativeLinkOptions, DerivativeLinkReport,
    DerivativeMatchRow,
};
use crate::repo::{compile_path_regex, matches_rel_path_filter_with_regex, normalize_subsec};

pub(super) struct PlanContext<'a> {
    pub(super) opts: &'a DerivativeLinkOptions,
    date_from: Option<String>,
    date_to: Option<String>,
    compiled_path_regex: Option<regex::Regex>,
    evidence_needle: Option<String>,
}

impl<'a> PlanContext<'a> {
    pub(super) fn new(opts: &'a DerivativeLinkOptions) -> DbResult<Self> {
        let date_from = opts.captured_from.as_deref().map(|raw| {
            let s = raw.trim();
            match s.len() {
                4 => format!("{s}-01-01T00:00:00"),
                7 => format!("{s}-01T00:00:00"),
                10 => format!("{s}T00:00:00"),
                _ => s.to_string(),
            }
        });
        let date_to = opts.captured_to.as_deref().map(|raw| {
            let s = raw.trim();
            match s.len() {
                4 => format!("{s}-12-31T23:59:59"),
                7 => format!("{s}-31T23:59:59"),
                10 => format!("{s}T23:59:59"),
                _ => s.to_string(),
            }
        });
        let compiled_path_regex = opts
            .path_regex
            .as_deref()
            .map(compile_path_regex)
            .transpose()?;
        let evidence_needle = opts
            .evidence_contains
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        Ok(Self {
            opts,
            date_from,
            date_to,
            compiled_path_regex,
            evidence_needle,
        })
    }

    pub(super) fn in_storage_scope(&self, j: &AssetBrief) -> bool {
        if let Some(ref f) = self.date_from {
            if j.captured_at.as_str() < f.as_str() {
                return false;
            }
        }
        if let Some(ref t) = self.date_to {
            if j.captured_at.as_str() > t.as_str() {
                return false;
            }
        }
        self.in_path_scope(j)
    }

    pub(super) fn in_path_scope(&self, a: &AssetBrief) -> bool {
        a.files.iter().any(|f| {
            let storage_ok = match &self.opts.storage_id {
                Some(sid) => f.storage_id == *sid,
                None => true,
            };
            storage_ok
                && matches_rel_path_filter_with_regex(
                    &f.rel_path,
                    self.opts.path_prefix.as_deref(),
                    self.opts.path_contains.as_deref(),
                    self.compiled_path_regex.as_ref(),
                )
        })
    }

    pub(super) fn in_video_date_scope(
        &self,
        cand: &AssetBrief,
        target: Option<&AssetBrief>,
    ) -> bool {
        if self.date_from.is_none() && self.date_to.is_none() {
            return true;
        }
        let eff_ts = if is_valid_captured_at(&cand.captured_at) {
            Some(cand.captured_at.as_str())
        } else {
            target
                .map(|t| t.captured_at.as_str())
                .filter(|s| is_valid_captured_at(s))
        };
        let Some(ts) = eff_ts else {
            return false;
        };
        if let Some(ref f) = self.date_from {
            if ts < f.as_str() {
                return false;
            }
        }
        if let Some(ref t) = self.date_to {
            if ts > t.as_str() {
                return false;
            }
        }
        true
    }

    pub(super) fn confidence_passes(&self, conf: DerivativeConfidence) -> bool {
        if conf < self.opts.min_confidence {
            return false;
        }
        if let Some(exact) = self.opts.exact_confidence {
            if conf != exact {
                return false;
            }
        }
        true
    }

    pub(super) fn evidence_passes(&self, ev_key: &str) -> bool {
        match &self.evidence_needle {
            Some(sub) => ev_key.to_ascii_lowercase().contains(sub.as_str()),
            None => true,
        }
    }
}

pub(super) struct EvidenceEvaluation {
    pub(super) confidence: DerivativeConfidence,
    pub(super) evidence: String,
    pub(super) matched_signals: Vec<String>,
    pub(super) missing_signals: Vec<String>,
}

pub(super) fn evaluate_photo_evidence(
    cand: &AssetBrief,
    target: &AssetBrief,
    reason: &str,
) -> EvidenceEvaluation {
    let is_j2j = reason.starts_with("jpeg_to_jpeg:");
    let is_wpv = reason == "wpv_asset_id";
    let is_unique = reason == "timestamp_unique";

    // `is_compatible` already guaranteed no conflicts whenever both sides are present.
    let serial_matched = cand.camera_serial.is_some() && target.camera_serial.is_some();
    let model_matched = cand.camera_model.is_some() && target.camera_model.is_some();
    let subsec_matched = normalize_subsec(cand.captured_subsec.as_deref()).is_some()
        && normalize_subsec(target.captured_subsec.as_deref()).is_some();
    let stem_matched = cand.files.iter().any(|cf| {
        target.files.iter().any(|tf| {
            derivative_stem_matches(&cf.file_stem, &tf.file_stem)
                || (is_j2j && derivative_stem_matches(&tf.file_stem, &cf.file_stem))
        })
    });
    let exposure_matched = cand.focal_length_mm.is_some()
        && target.focal_length_mm == cand.focal_length_mm
        && cand.f_number.is_some()
        && target.f_number == cand.f_number
        && cand.shutter_speed_str.is_some()
        && target.shutter_speed_str == cand.shutter_speed_str
        && cand.iso.is_some()
        && target.iso == cand.iso;

    let mut matched = Vec::new();
    if is_wpv {
        matched.push("wpv_id".to_string());
    }
    matched.push("ts".to_string());
    if serial_matched {
        matched.push("serial".to_string());
    }
    if subsec_matched {
        matched.push("subsec".to_string());
    }
    if model_matched {
        matched.push("model".to_string());
    }
    if stem_matched {
        matched.push("stem".to_string());
    }
    if exposure_matched {
        matched.push("exposure".to_string());
    }
    if is_unique {
        matched.push("unique".to_string());
    }

    let mut missing = Vec::new();
    if !serial_matched {
        missing.push("no-serial".to_string());
    }
    if !model_matched {
        missing.push("no-model".to_string());
    }

    let confidence =
        if is_wpv || serial_matched || (subsec_matched && model_matched && stem_matched) {
            DerivativeConfidence::High
        } else if model_matched
            || (subsec_matched && stem_matched)
            || (exposure_matched && stem_matched)
        {
            DerivativeConfidence::Medium
        } else {
            DerivativeConfidence::Low
        };

    let prefix = if is_j2j { "j2j:" } else { "" };
    let evidence = if missing.is_empty() {
        format!("{prefix}{}", matched.join("+"))
    } else {
        format!("{prefix}{} ({})", matched.join("+"), missing.join(","))
    };
    EvidenceEvaluation {
        confidence,
        evidence,
        matched_signals: matched,
        missing_signals: missing,
    }
}

/// Filter by confidence and evidence, and record the match in `report`.
/// Returns `true` if the match was accepted and recorded, `false` if filtered out.
pub(super) fn record_match(
    report: &mut DerivativeLinkReport,
    ctx: &PlanContext<'_>,
    cand: &AssetBrief,
    target: &AssetBrief,
    captured_at: String,
    reason: &str,
    eval: EvidenceEvaluation,
) -> bool {
    if !ctx.confidence_passes(eval.confidence) {
        report.filtered_by_confidence += 1;
        return false;
    }
    let ev_key = format!("[{}] {}", eval.confidence.short_label().trim(), eval.evidence);
    if !ctx.evidence_passes(&ev_key) {
        report.filtered_by_evidence += 1;
        return false;
    }
    report.linked_assets += 1;
    report.linked_files += cand.files.len() as u64;
    *report
        .by_confidence
        .entry(eval.confidence.as_str().to_string())
        .or_insert(0) += 1;
    *report.by_evidence.entry(ev_key).or_insert(0) += 1;
    *report.by_reason.entry(reason.to_string()).or_insert(0) += 1;
    report.matches.push(DerivativeMatchRow {
        derivative_asset_id: cand.asset_id,
        target_asset_id: target.asset_id,
        derivative_file_ids: cand.files.iter().map(|f| f.file_id).collect(),
        derivative_path: primary_path(cand),
        target_path: primary_path(target),
        captured_at,
        match_reason: reason.to_string(),
        confidence: eval.confidence,
        evidence: eval.evidence,
        matched_signals: eval.matched_signals,
        missing_signals: eval.missing_signals,
    });
    true
}

pub(super) fn record_ambiguous(
    report: &mut DerivativeLinkReport,
    cand: &AssetBrief,
    captured_at: String,
    candidates: &[&AssetBrief],
) {
    report.ambiguous_skipped += 1;
    if report.ambiguous_samples.len() < 20 {
        report.ambiguous_samples.push(DerivativeAmbiguousRow {
            derivative_asset_id: cand.asset_id,
            derivative_path: primary_path(cand),
            captured_at,
            candidate_paths: candidates.iter().take(4).map(|c| primary_path(c)).collect(),
        });
    }
}
