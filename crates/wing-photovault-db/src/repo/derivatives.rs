use super::*;
/// Check if a derivative JPEG stem matches or cleanly contains an original file stem
/// (e.g. `IMG_1364_1920x1200`, `_05A6547_1`, `1M5A1060-Edit`, `F-15_MG_8001`).
fn derivative_stem_matches(deriv_stem: &str, orig_stem: &str) -> bool {
    let ds = deriv_stem.trim().to_ascii_lowercase();
    let os = orig_stem.trim().to_ascii_lowercase();
    if ds.is_empty() || os.is_empty() {
        return false;
    }
    if ds == os {
        return true;
    }
    if os.len() < 4 {
        return false;
    }
    let Some(idx) = ds.find(&os) else {
        return false;
    };
    let os_bytes = os.as_bytes();
    let ds_bytes = ds.as_bytes();
    let before_ok = idx == 0
        || !ds_bytes[idx - 1].is_ascii_alphanumeric()
        || !os_bytes[0].is_ascii_alphanumeric();
    let after = idx + os.len();
    let after_ok = after == ds.len() || !ds_bytes[after].is_ascii_alphanumeric();
    before_ok && after_ok
}

/// Extract a DCF 8-character camera frame identifier `(series_key, frame_number)` from a stem
/// such as `1M5A6388`, `IMG_1234_edit`, `_MG_0010`, `CRW_6525`, `DSC01234`, or legacy Canon
/// `NNN_MMMM` (e.g. `146_4698`, `147_4703`).
fn extract_dcf_camera_frame(stem: &str) -> Option<(String, u32)> {
    let s = stem.trim();
    let bytes = s.as_bytes();
    if bytes.len() < 8 {
        return None;
    }
    if bytes.len() > 8 && bytes[8].is_ascii_alphanumeric() {
        return None;
    }
    let prefix = &bytes[..4];
    let digits = &bytes[4..8];
    if !digits.iter().all(|b| b.is_ascii_digit()) {
        return None;
    }

    // Legacy Canon `NNN_MMMM` (3-digit folder number + '_' + 4-digit frame number, e.g. `146_4698`).
    // Normalize to a common series key `"#nnn_"` and encode `(folder * 10_000 + frame)` so
    // folder-rollover bursts (`146_4700` vs `147_4703`) are cleanly detected as distinct frames.
    if prefix[0].is_ascii_digit()
        && prefix[1].is_ascii_digit()
        && prefix[2].is_ascii_digit()
        && prefix[3] == b'_'
    {
        let folder = std::str::from_utf8(&prefix[..3]).ok()?.parse::<u32>().ok()?;
        let frame = std::str::from_utf8(digits).ok()?.parse::<u32>().ok()?;
        return Some(("#nnn_".to_string(), folder * 10_000 + frame));
    }

    if !prefix
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
        || !prefix.iter().any(|b| b.is_ascii_alphabetic())
    {
        return None;
    }
    let prefix_str = std::str::from_utf8(prefix).ok()?.to_ascii_lowercase();
    let num = std::str::from_utf8(digits).ok()?.parse::<u32>().ok()?;
    Some((prefix_str, num))
}

fn dcf_prefixes_same_camera_series(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    // Canon AdobeRGB replaces first char with '_' (e.g. `img_` <-> `_mg_`, `1m5a` <-> `_m5a`)
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    ab.len() == 4
        && bb.len() == 4
        && ab[1..] == bb[1..]
        && (ab[0] == b'_' || bb[0] == b'_')
}

/// Fail-Closed guard against high-speed burst false positives (e.g. 30fps `1M5A6388.JPG` vs
/// `1M5A6387.CR3` sharing the same 1/100s `timestamp+subsec`).
fn has_conflicting_camera_frame_stems<'a, I1, I2>(j_stems: I1, r_stems: I2) -> bool
where
    I1: IntoIterator<Item = &'a str>,
    I2: IntoIterator<Item = &'a str>,
{
    let j_frames: Vec<(String, u32)> = j_stems
        .into_iter()
        .filter_map(extract_dcf_camera_frame)
        .collect();
    let r_frames: Vec<(String, u32)> = r_stems
        .into_iter()
        .filter_map(extract_dcf_camera_frame)
        .collect();
    let mut found_match = false;
    let mut found_conflict = false;
    for (jp, jn) in &j_frames {
        for (rp, rn) in &r_frames {
            if dcf_prefixes_same_camera_series(jp, rp) {
                if jn == rn {
                    found_match = true;
                } else {
                    found_conflict = true;
                }
            }
        }
    }
    found_conflict && !found_match
}

fn is_enhanced_dng_stem(stem: &str) -> bool {
    let lower = stem.to_ascii_lowercase();
    const SUFFIXES: &[&str] = &[
        "-enhanced-nr",
        "_enhanced-nr",
        "_enhanced_nr",
        "-enhanced-sr",
        "_enhanced-sr",
        "_enhanced_sr",
        "-enhanced",
        "_enhanced",
        "-denoise",
        "_denoise",
        "-強化-nr",
        "_強化-nr",
        "_強化_nr",
        "-強化-sr",
        "_強化-sr",
        "_強化_sr",
        "-強化",
        "_強化",
    ];
    SUFFIXES.iter().any(|s| lower.ends_with(s) || lower.contains(s))
}

fn is_derivative_like_path(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    const KEYWORDS: &[&str] = &[
        "/retouch",
        "retouched/",
        "/edit/",
        "/edited/",
        "/export/",
        "/exported/",
        "/work/",
        "/small/",
        "/web/",
        "/sns/",
        "/wallpaper/",
        "/for_print/",
        "/photoshop/",
        "/lightroom/",
        "/resize",
    ];
    KEYWORDS.iter().any(|k| lower.contains(k))
}


const DERIVATIVE_FILES: &str = "SELECT f.id, f.asset_id, (SELECT id FROM storage_config WHERE storage_key=f.storage_key), f.rel_path, f.file_stem,
                        COALESCE(c.format, ''), COALESCE(c.media_kind, ''), f.byte_size
                 FROM files f
                 LEFT JOIN contents c ON c.id = f.content_id
                 WHERE f.presence = 'present'
                   AND f.asset_id IS NOT NULL
                   AND f.role != 'sidecar'";

fn plan_derivatives(
    conn: &Connection,
    files_sql: &str,
    opts: &DerivativeLinkOptions,
) -> DbResult<DerivativeLinkReport> {
    #[derive(Debug, Clone)]
    struct FileBrief {
        file_id: i64,
        storage_id: String,
        rel_path: String,
        file_stem: String,
        format: String,
        media_kind: String,
        byte_size: i64,
    }

    #[derive(Debug, Clone)]
    struct AssetBrief {
        asset_id: i64,
        captured_at: String,
        captured_subsec: Option<String>,
        camera_model: Option<String>,
        camera_serial: Option<String>,
        focal_length_mm: Option<f64>,
        f_number: Option<f64>,
        shutter_speed_str: Option<String>,
        iso: Option<i64>,
        pixel_area: i64,
        duration_ms: Option<i64>,
        has_curation: bool,
        has_raw: bool,
        has_jpeg: bool,
        has_video: bool,
        files: Vec<FileBrief>,
    }

    let is_valid_captured_at =
        |ts: &str| -> bool { ts.len() >= 19 && &ts[..4] >= "1970" && &ts[..4] <= "2999" };

    let mut files_by_asset: HashMap<i64, Vec<FileBrief>> = HashMap::new();
    {
        let mut stmt = conn.prepare(files_sql)?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(1)?,
                FileBrief {
                    file_id: r.get(0)?,
                    storage_id: r.get(2)?,
                    rel_path: r.get(3)?,
                    file_stem: r.get(4)?,
                    format: r.get(5)?,
                    media_kind: r.get(6)?,
                    byte_size: r.get(7)?,
                },
            ))
        })?;
        for row in rows {
            let (aid, fb) = row?;
            files_by_asset.entry(aid).or_default().push(fb);
        }
    }

    let mut raw_by_ts: HashMap<String, Vec<AssetBrief>> = HashMap::new();
    let mut dng_only: Vec<AssetBrief> = Vec::new();
    let mut jpg_only: Vec<AssetBrief> = Vec::new();
    let mut video_only: Vec<AssetBrief> = Vec::new();

    {
        let mut stmt = conn.prepare(
            "SELECT id, captured_at, captured_subsec, camera_model, camera_serial,
                    focal_length_mm, f_number, shutter_speed_str, iso, width, height,
                    duration_ms,
                    (CASE WHEN rating > 0 OR pick_status != 'unreviewed' OR is_favorite != 0 OR hot_pinned != 0 THEN 1 ELSE 0 END)
             FROM assets",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<f64>>(5)?,
                r.get::<_, Option<f64>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<i64>>(8)?,
                r.get::<_, Option<i64>>(9)?,
                r.get::<_, Option<i64>>(10)?,
                r.get::<_, Option<i64>>(11)?,
                r.get::<_, i64>(12)? != 0,
            ))
        })?;
        for row in rows {
            let (
                asset_id,
                captured_at_opt,
                captured_subsec,
                camera_model,
                camera_serial,
                focal_length_mm,
                f_number,
                shutter_speed_str,
                iso,
                width,
                height,
                duration_ms,
                has_curation,
            ) = row?;
            let Some(mut files) = files_by_asset.remove(&asset_id) else {
                continue;
            };
            files.sort_by(|a, b| {
                a.rel_path
                    .cmp(&b.rel_path)
                    .then_with(|| a.file_id.cmp(&b.file_id))
            });
            let has_raw = files.iter().any(|f| f.media_kind == "raw");
            let has_non_dng_raw = files
                .iter()
                .any(|f| f.media_kind == "raw" && !f.format.eq_ignore_ascii_case("dng"));
            let has_dng = files.iter().any(|f| f.format.eq_ignore_ascii_case("dng"));
            let has_jpeg = files.iter().any(|f| f.format == "jpeg");
            let has_video = files.iter().any(|f| f.media_kind == "video");
            let captured_at = captured_at_opt.unwrap_or_default();
            let valid_ts = is_valid_captured_at(&captured_at);
            if !has_video && !valid_ts {
                continue;
            }
            let pixel_area = width.unwrap_or(0).saturating_mul(height.unwrap_or(0));
            let brief = AssetBrief {
                asset_id,
                captured_at: captured_at.clone(),
                captured_subsec,
                camera_model,
                camera_serial,
                focal_length_mm,
                f_number,
                shutter_speed_str,
                iso,
                pixel_area,
                duration_ms,
                has_curation,
                has_raw,
                has_jpeg,
                has_video,
                files,
            };
            if has_non_dng_raw && valid_ts {
                raw_by_ts.entry(captured_at).or_default().push(brief);
            } else if has_dng && !brief.has_video && valid_ts {
                dng_only.push(brief);
            } else if brief.has_jpeg && !brief.has_video && valid_ts {
                jpg_only.push(brief);
            } else if brief.has_video && !brief.has_raw && !brief.has_jpeg {
                video_only.push(brief);
            }
        }
    }

    // Classify DNG-only assets safely:
    // - If a non-DNG RAW original (CR3/CR2/NEF/ARW/etc.) exists at the same `captured_at`,
    //   OR the DNG stem carries a Lightroom/ACR Enhanced suffix (`-Enhanced-NR`, `-強化-NR`, etc.),
    //   treat it as a derivative candidate (Phase 1 RAW-anchored linking only).
    // - Otherwise keep it in `raw_by_ts` as a native camera DNG original (e.g. Leica / Ricoh / DJI).
    for dng in dng_only {
        let has_enhanced_suffix = dng.files.iter().any(|f| is_enhanced_dng_stem(&f.file_stem));
        if raw_by_ts.contains_key(&dng.captured_at) || has_enhanced_suffix {
            jpg_only.push(dng);
        } else {
            raw_by_ts
                .entry(dng.captured_at.clone())
                .or_default()
                .push(dng);
        }
    }

    // Sort deterministically by asset_id
    jpg_only.sort_by_key(|a| a.asset_id);
    for v in raw_by_ts.values_mut() {
        v.sort_by_key(|a| a.asset_id);
    }

    let is_compatible = |j: &AssetBrief, r: &AssetBrief| -> bool {
        opt_eq_ci_if_both(&j.camera_model, &r.camera_model)
            && opt_serial_eq_if_both(&j.camera_serial, &r.camera_serial)
            && opt_subsec_eq_if_both(&j.captured_subsec, &r.captured_subsec)
            && !has_conflicting_camera_frame_stems(
                j.files.iter().map(|f| f.file_stem.as_str()),
                r.files.iter().map(|f| f.file_stem.as_str()),
            )
    };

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
    let in_storage_scope = |j: &AssetBrief| -> bool {
        if let Some(ref f) = date_from {
            if j.captured_at.as_str() < f.as_str() {
                return false;
            }
        }
        if let Some(ref t) = date_to {
            if j.captured_at.as_str() > t.as_str() {
                return false;
            }
        }
        j.files.iter().any(|f| {
            let storage_ok = match &opts.storage_id {
                Some(sid) => f.storage_id == *sid,
                None => true,
            };
            storage_ok
                && matches_rel_path_filter_with_regex(
                    &f.rel_path,
                    opts.path_prefix.as_deref(),
                    opts.path_contains.as_deref(),
                    compiled_path_regex.as_ref(),
                )
        })
    };

    let primary_path = |a: &AssetBrief| -> String {
        a.files
            .iter()
            .find(|f| f.media_kind == "raw")
            .or_else(|| a.files.first())
            .map(|f| f.rel_path.clone())
            .unwrap_or_default()
    };

    let evaluate_evidence = |cand: &AssetBrief,
                             target: &AssetBrief,
                             reason: &str|
     -> (DerivativeConfidence, String, Vec<String>, Vec<String>) {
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
        (confidence, evidence, matched, missing)
    };

    let confidence_passes = |conf: DerivativeConfidence| -> bool {
        if conf < opts.min_confidence {
            return false;
        }
        if let Some(exact) = opts.exact_confidence {
            if conf != exact {
                return false;
            }
        }
        true
    };
    let evidence_needle = opts
        .evidence_contains
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let evidence_passes = |ev_key: &str| -> bool {
        match &evidence_needle {
            Some(sub) => ev_key.to_ascii_lowercase().contains(sub.as_str()),
            None => true,
        }
    };

    let mut report = DerivativeLinkReport {
        dry_run: opts.dry_run,
        scanned_jpeg_assets: jpg_only.iter().filter(|j| in_storage_scope(j)).count() as u64,
        scanned_video_assets: 0,
        ..Default::default()
    };
    let mut handled_ids: HashSet<i64> = HashSet::new();

    // Phase 1: JPEG-only -> RAW-backed Original Asset
    for j in &jpg_only {
        if !in_storage_scope(j) {
            continue;
        }
        let Some(raw_cands) = raw_by_ts.get(&j.captured_at) else {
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
                let (confidence, evidence, matched_signals, missing_signals) =
                    evaluate_evidence(j, target, reason);
                if !confidence_passes(confidence) {
                    report.filtered_by_confidence += 1;
                    continue;
                }
                let ev_key = format!("[{}] {}", confidence.short_label().trim(), evidence);
                if !evidence_passes(&ev_key) {
                    report.filtered_by_evidence += 1;
                    continue;
                }
                report.linked_assets += 1;
                report.linked_files += j.files.len() as u64;
                *report
                    .by_confidence
                    .entry(confidence.as_str().to_string())
                    .or_insert(0) += 1;
                *report.by_evidence.entry(ev_key).or_insert(0) += 1;
                *report.by_reason.entry(reason.to_string()).or_insert(0) += 1;
                report.matches.push(DerivativeMatchRow {
                    derivative_asset_id: j.asset_id,
                    target_asset_id: target.asset_id,
                    derivative_file_ids: j.files.iter().map(|f| f.file_id).collect(),
                    derivative_path: primary_path(j),
                    target_path: primary_path(target),
                    captured_at: j.captured_at.clone(),
                    match_reason: reason.to_string(),
                    confidence,
                    evidence,
                    matched_signals,
                    missing_signals,
                });
            }
            None => {
                report.ambiguous_skipped += 1;
                if report.ambiguous_samples.len() < 20 {
                    report.ambiguous_samples.push(DerivativeAmbiguousRow {
                        derivative_asset_id: j.asset_id,
                        derivative_path: primary_path(j),
                        captured_at: j.captured_at.clone(),
                        candidate_paths: compat.iter().take(4).map(|c| primary_path(c)).collect(),
                    });
                }
            }
        }
    }

    // Phase 2: Remaining JPEG-only -> JPEG-only (same captured_at + compatible + stem-related)
    if opts.include_jpeg_to_jpeg {
        let mut rem_by_ts: HashMap<String, Vec<&AssetBrief>> = HashMap::new();
        for j in &jpg_only {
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
                if !in_storage_scope(cand) {
                    continue;
                }
                let anchors: Vec<&AssetBrief> = ordered[..idx]
                    .iter()
                    .copied()
                    .filter(|anc| !absorbed.contains(&anc.asset_id))
                    .filter(|anc| is_compatible(cand, anc))
                    .filter(|anc| {
                        cand.files.iter().any(|cf| {
                            anc.files.iter().any(|af| {
                                derivative_stem_matches(&cf.file_stem, &af.file_stem)
                                    || derivative_stem_matches(&af.file_stem, &cf.file_stem)
                            })
                        })
                    })
                    .collect();
                if anchors.len() == 1 {
                    let target = anchors[0];
                    let reason = "jpeg_to_jpeg:timestamp+stem";
                    let (confidence, evidence, matched_signals, missing_signals) =
                        evaluate_evidence(cand, target, reason);
                    if !confidence_passes(confidence) {
                        report.filtered_by_confidence += 1;
                        continue;
                    }
                    let ev_key = format!("[{}] {}", confidence.short_label().trim(), evidence);
                    if !evidence_passes(&ev_key) {
                        report.filtered_by_evidence += 1;
                        continue;
                    }
                    absorbed.insert(cand.asset_id);
                    report.linked_assets += 1;
                    report.linked_files += cand.files.len() as u64;
                    *report
                        .by_confidence
                        .entry(confidence.as_str().to_string())
                        .or_insert(0) += 1;
                    *report.by_evidence.entry(ev_key).or_insert(0) += 1;
                    *report.by_reason.entry(reason.to_string()).or_insert(0) += 1;
                    report.matches.push(DerivativeMatchRow {
                        derivative_asset_id: cand.asset_id,
                        target_asset_id: target.asset_id,
                        derivative_file_ids: cand.files.iter().map(|f| f.file_id).collect(),
                        derivative_path: primary_path(cand),
                        target_path: primary_path(target),
                        captured_at: cand.captured_at.clone(),
                        match_reason: reason.to_string(),
                        confidence,
                        evidence,
                        matched_signals,
                        missing_signals,
                    });
                }
            }
        }
    }

    // Phase 3: Video-only -> Video-only derivatives (e.g. transcoded `.mp4` -> original `.MOV`/`.AVI`)
    if opts.include_video_to_video && video_only.len() >= 2 {
        video_only.sort_by_key(|a| a.asset_id);

        let in_video_path_scope = |v: &AssetBrief| -> bool {
            v.files.iter().any(|f| {
                let storage_ok = match &opts.storage_id {
                    Some(sid) => f.storage_id == *sid,
                    None => true,
                };
                storage_ok
                    && matches_rel_path_filter_with_regex(
                        &f.rel_path,
                        opts.path_prefix.as_deref(),
                        opts.path_contains.as_deref(),
                        compiled_path_regex.as_ref(),
                    )
            })
        };

        let in_video_date_scope = |cand: &AssetBrief, target: Option<&AssetBrief>| -> bool {
            if date_from.is_none() && date_to.is_none() {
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
            if let Some(ref f) = date_from {
                if ts < f.as_str() {
                    return false;
                }
            }
            if let Some(ref t) = date_to {
                if ts > t.as_str() {
                    return false;
                }
            }
            true
        };

        report.scanned_video_assets =
            video_only.iter().filter(|v| in_video_path_scope(v)).count() as u64;

        let video_container_rank = |a: &AssetBrief| -> u8 {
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
        };

        let video_anchor_cmp = |a: &AssetBrief, b: &AssetBrief| -> std::cmp::Ordering {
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
        };

        let opt_duration_compatible_if_both = |a: Option<i64>, b: Option<i64>| -> bool {
            match (a, b) {
                (Some(da), Some(db)) if da > 0 && db > 0 => {
                    let tol = ((da.max(db) as u64) / 20).max(2_000);
                    da.abs_diff(db) <= tol
                }
                _ => true,
            }
        };

        let is_video_compatible = |cand: &AssetBrief, anc: &AssetBrief| -> bool {
            opt_eq_ci_if_both(&cand.camera_model, &anc.camera_model)
                && opt_serial_eq_if_both(&cand.camera_serial, &anc.camera_serial)
                && opt_duration_compatible_if_both(cand.duration_ms, anc.duration_ms)
                && !has_conflicting_camera_frame_stems(
                    cand.files.iter().map(|f| f.file_stem.as_str()),
                    anc.files.iter().map(|f| f.file_stem.as_str()),
                )
        };

        let shares_dir = |a: &AssetBrief, b: &AssetBrief| -> bool {
            a.files.iter().any(|af| {
                let ad = dir_key(&af.rel_path);
                b.files.iter().any(|bf| dir_key(&bf.rel_path) == ad)
            })
        };

        let video_stems_related = |cand: &AssetBrief, anc: &AssetBrief| -> bool {
            cand.files.iter().any(|cf| {
                anc.files.iter().any(|af| {
                    derivative_stem_matches(&cf.file_stem, &af.file_stem)
                        || derivative_stem_matches(&af.file_stem, &cf.file_stem)
                })
            })
        };

        let evaluate_video_evidence =
            |cand: &AssetBrief,
             target: &AssetBrief,
             reason: &str|
             -> (DerivativeConfidence, String, Vec<String>, Vec<String>) {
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
                let stem_matched = video_stems_related(cand, target);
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
                    || (ts_matched
                        && stem_matched
                        && (model_matched || duration_matched || same_dir))
                {
                    DerivativeConfidence::High
                } else if (same_dir
                    && stem_matched
                    && (duration_matched || model_matched || fmt_upgrade))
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
                (confidence, evidence, matched, missing)
            };

        let mut video_absorbed: HashSet<i64> = HashSet::new();
        let mut record_video_match =
            |cand: &AssetBrief,
             target: &AssetBrief,
             reason: &str,
             absorbed_set: &mut HashSet<i64>| {
                let (confidence, evidence, matched_signals, missing_signals) =
                    evaluate_video_evidence(cand, target, reason);
                if !confidence_passes(confidence) {
                    report.filtered_by_confidence += 1;
                    return;
                }
                let ev_key = format!("[{}] {}", confidence.short_label().trim(), evidence);
                if !evidence_passes(&ev_key) {
                    report.filtered_by_evidence += 1;
                    return;
                }
                absorbed_set.insert(cand.asset_id);
                report.linked_assets += 1;
                report.linked_files += cand.files.len() as u64;
                *report
                    .by_confidence
                    .entry(confidence.as_str().to_string())
                    .or_insert(0) += 1;
                *report.by_evidence.entry(ev_key).or_insert(0) += 1;
                *report.by_reason.entry(reason.to_string()).or_insert(0) += 1;
                let display_ts = if is_valid_captured_at(&cand.captured_at) {
                    cand.captured_at.clone()
                } else {
                    target.captured_at.clone()
                };
                report.matches.push(DerivativeMatchRow {
                    derivative_asset_id: cand.asset_id,
                    target_asset_id: target.asset_id,
                    derivative_file_ids: cand.files.iter().map(|f| f.file_id).collect(),
                    derivative_path: primary_path(cand),
                    target_path: primary_path(target),
                    captured_at: display_ts,
                    match_reason: reason.to_string(),
                    confidence,
                    evidence,
                    matched_signals,
                    missing_signals,
                });
            };

        // Priority 0: Exact WPV_<ASSETID> prefix embedded by `find --copy-to --unique-names`
        let video_by_id: HashMap<i64, &AssetBrief> =
            video_only.iter().map(|v| (v.asset_id, v)).collect();
        for cand in &video_only {
            if video_absorbed.contains(&cand.asset_id) || !in_video_path_scope(cand) {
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
                if in_video_date_scope(cand, Some(target)) {
                    record_video_match(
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
        for v in &video_only {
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
                if video_absorbed.contains(&cand.asset_id) || !in_video_path_scope(cand) {
                    continue;
                }
                let anchors: Vec<&AssetBrief> = ordered[..idx]
                    .iter()
                    .copied()
                    .filter(|anc| !video_absorbed.contains(&anc.asset_id))
                    .filter(|anc| is_video_compatible(cand, anc))
                    .filter(|anc| video_stems_related(cand, anc))
                    .collect();
                if anchors.len() == 1 {
                    let target = anchors[0];
                    if in_video_date_scope(cand, Some(target)) {
                        record_video_match(
                            cand,
                            target,
                            "video_to_video:timestamp+stem",
                            &mut video_absorbed,
                        );
                    }
                } else if anchors.len() > 1 && in_video_date_scope(cand, None) {
                    report.ambiguous_skipped += 1;
                    if report.ambiguous_samples.len() < 20 {
                        report.ambiguous_samples.push(DerivativeAmbiguousRow {
                            derivative_asset_id: cand.asset_id,
                            derivative_path: primary_path(cand),
                            captured_at: cand.captured_at.clone(),
                            candidate_paths: anchors
                                .iter()
                                .take(4)
                                .map(|c| primary_path(c))
                                .collect(),
                        });
                    }
                }
            }
        }

        // Priority 2: Same directory + stem match (handles transcoded `.mp4` with stripped/shifted `captured_at`)
        let mut vid_by_dir: HashMap<String, Vec<&AssetBrief>> = HashMap::new();
        for v in &video_only {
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
                if video_absorbed.contains(&cand.asset_id) || !in_video_path_scope(cand) {
                    continue;
                }
                let anchors: Vec<&AssetBrief> = ordered[..idx]
                    .iter()
                    .copied()
                    .filter(|anc| !video_absorbed.contains(&anc.asset_id))
                    .filter(|anc| is_video_compatible(cand, anc))
                    .filter(|anc| video_stems_related(cand, anc))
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
                    if in_video_date_scope(cand, Some(target)) {
                        record_video_match(
                            cand,
                            target,
                            "video_to_video:same_dir+stem",
                            &mut video_absorbed,
                        );
                    }
                } else if anchors.len() > 1 && in_video_date_scope(cand, anchors.first().copied()) {
                    report.ambiguous_skipped += 1;
                    if report.ambiguous_samples.len() < 20 {
                        report.ambiguous_samples.push(DerivativeAmbiguousRow {
                            derivative_asset_id: cand.asset_id,
                            derivative_path: primary_path(cand),
                            captured_at: if is_valid_captured_at(&cand.captured_at) {
                                cand.captured_at.clone()
                            } else {
                                anchors[0].captured_at.clone()
                            },
                            candidate_paths: anchors
                                .iter()
                                .take(4)
                                .map(|c| primary_path(c))
                                .collect(),
                        });
                    }
                }
            }
        }
    }

    Ok(report)
}

fn plan_unlink_v11(
    conn: &Connection,
    file_id: i64,
    all_copies: bool,
) -> DbResult<UnlinkDerivativePlan> {
    struct UnlinkTargetRow {
        old_asset_opt: Option<i64>,
        content_id_opt: Option<i64>,
        storage_id: String,
        rel_path: String,
        role: String,
        presence: String,
    }

    let row = conn
        .query_row(
            "SELECT asset_id, content_id, (SELECT id FROM storage_config WHERE storage_key=files.storage_key), rel_path, role, presence
             FROM files
             WHERE id = ?1",
            params![file_id],
            |r| {
                Ok(UnlinkTargetRow {
                    old_asset_opt: r.get(0)?,
                    content_id_opt: r.get(1)?,
                    storage_id: r.get(2)?,
                    rel_path: r.get(3)?,
                    role: r.get(4)?,
                    presence: r.get(5)?,
                })
            },
        )
        .optional()?;
    let Some(UnlinkTargetRow {
        old_asset_opt,
        content_id_opt,
        storage_id,
        rel_path,
        role,
        presence,
    }) = row
    else {
        return Err(DbError::InvalidInput(format!(
            "file #{file_id} not found in catalog"
        )));
    };
    if role != "exported" {
        return Err(DbError::InvalidInput(format!(
            "file #{file_id} ({storage_id}:{rel_path}) has role '{role}', not 'exported'"
        )));
    }
    if presence != "present" {
        return Err(DbError::InvalidInput(format!(
            "file #{file_id} ({storage_id}:{rel_path}) is not present (presence={presence})"
        )));
    }
    let old_asset_id = old_asset_opt
        .ok_or_else(|| DbError::InvalidInput(format!("file #{file_id} has no parent asset_id")))?;

    let affected_files: Vec<UnlinkAffectedFile> = if let Some(cid) = content_id_opt {
        let mut stmt = conn.prepare(
            "SELECT id, (SELECT id FROM storage_config WHERE storage_key=files.storage_key), rel_path, role, presence
             FROM files
             WHERE content_id = ?1
               AND (asset_id = ?2 OR id = ?3)
             ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map(params![cid, old_asset_id, file_id], |r| {
                Ok(UnlinkAffectedFile {
                    file_id: r.get(0)?,
                    storage_id: r.get(1)?,
                    rel_path: r.get(2)?,
                    role: r.get(3)?,
                    presence: r.get(4)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    } else {
        vec![UnlinkAffectedFile {
            file_id,
            storage_id: storage_id.clone(),
            rel_path: rel_path.clone(),
            role,
            presence,
        }]
    };

    if affected_files.len() > 1 && !all_copies {
        let copies_desc: Vec<String> = affected_files
            .iter()
            .map(|f| {
                format!(
                    "#{} {}:/{} (role={}, presence={})",
                    f.file_id, f.storage_id, f.rel_path, f.role, f.presence
                )
            })
            .collect();
        return Err(DbError::InvalidInput(format!(
            "refusing single-file unlink for file #{file_id} ({storage_id}:/{rel_path}): {} copies share the same content on asset #{old_asset_id} [{}]. Re-run with `--all-copies` to unlink all copies of this content together.",
            affected_files.len(),
            copies_desc.join(", ")
        )));
    }

    Ok(UnlinkDerivativePlan {
        file_id,
        storage_id,
        rel_path,
        old_asset_id,
        content_id: content_id_opt,
        affected_files,
    })
}

impl Catalog {
    pub fn plan_derivative_jpegs(
        &self,
        opts: &DerivativeLinkOptions,
    ) -> DbResult<DerivativeLinkReport> {
        plan_derivatives(&self.inner.conn, DERIVATIVE_FILES, opts)
    }
    pub fn plan_unlink_derivative(&self, id: i64, all: bool) -> DbResult<UnlinkDerivativePlan> {
        plan_unlink_v11(&self.inner.conn, id, all)
    }
    pub fn unlink_derivative_file_with_scope(
        &mut self,
        id: i64,
        all: bool,
    ) -> DbResult<UnlinkDerivativeResult> {
        let tx = self
            .inner
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let plan = plan_unlink_v11(&tx, id, all)?;
        let cid = plan
            .content_id
            .ok_or_else(|| DbError::InvalidInput("missing derivative content".into()))?;
        tx.execute(
            "INSERT INTO assets(public_id,created_at,updated_at) VALUES(?1,?2,?2)",
            params![Uuid::now_v7().to_string(), crate::v11::now_utc_ns()?],
        )?;
        let new_asset_id = tx.last_insert_rowid();
        tx.execute(
            "DELETE FROM chosen WHERE asset_id=?1 AND content_id=?2",
            params![plan.old_asset_id, cid],
        )?;
        if tx.execute(
            "UPDATE asset_contents SET asset_id=?1 WHERE asset_id=?2 AND content_id=?3",
            params![new_asset_id, plan.old_asset_id, cid],
        )? != 1
        {
            return Err(DbError::InvalidInput("changed membership".into()));
        }
        for (table, role) in [("files", "role"), ("retained", "restore_role")] {
            tx.execute(&format!("UPDATE {table} SET {role}=CASE WHEN storage_key IN(SELECT storage_key FROM storage_config WHERE tier='backup') THEN 'backup' ELSE 'original' END WHERE {role}='exported' AND content_id=?1 AND asset_id=?2"),params![cid,new_asset_id])?;
        }
        for aid in [new_asset_id, plan.old_asset_id] {
            crate::v11::metadata::recompute_asset_metadata_in_tx(&tx, aid, true)?;
        }
        crate::v11::assets::bump_v11_catalog_generation(&tx)?;
        tx.commit()?;
        Ok(UnlinkDerivativeResult {
            file_id: id,
            storage_id: plan.storage_id,
            rel_path: plan.rel_path,
            old_asset_id: plan.old_asset_id,
            new_asset_id,
            affected_files: plan.affected_files,
        })
    }
    pub fn link_derivative_jpegs(
        &mut self,
        opts: &DerivativeLinkOptions,
    ) -> DbResult<DerivativeLinkReport> {
        if opts.dry_run {
            return self.plan_derivative_jpegs(opts);
        }
        let tx = self
            .inner
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let report = plan_derivatives(&tx, DERIVATIVE_FILES, opts)?;
        for m in &report.matches {
            tx.execute("UPDATE files SET role='exported' WHERE asset_id=?1 AND role NOT IN ('sidecar','deleted','trashed','quarantined')",[m.derivative_asset_id])?;
            tx.execute("UPDATE retained SET restore_role='exported' WHERE asset_id=?1 AND restore_role<>'sidecar'",[m.derivative_asset_id])?;
            crate::v11::V11Database::merge_in_tx(&tx, m.derivative_asset_id, m.target_asset_id)?;
        }
        tx.commit()?;
        Ok(report)
    }
}
