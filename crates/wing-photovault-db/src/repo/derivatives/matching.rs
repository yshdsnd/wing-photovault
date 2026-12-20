use super::classify::AssetBrief;
use crate::repo::{opt_eq_ci_if_both, opt_serial_eq_if_both, opt_subsec_eq_if_both};

/// Check if a derivative JPEG stem matches or cleanly contains an original file stem
/// (e.g. `IMG_1364_1920x1200`, `_05A6547_1`, `1M5A1060-Edit`, `F-15_MG_8001`).
pub(super) fn derivative_stem_matches(deriv_stem: &str, orig_stem: &str) -> bool {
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
pub(super) fn has_conflicting_camera_frame_stems<'a, I1, I2>(j_stems: I1, r_stems: I2) -> bool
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

pub(super) fn is_enhanced_dng_stem(stem: &str) -> bool {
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

pub(super) fn is_derivative_like_path(rel_path: &str) -> bool {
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

pub(super) fn is_compatible(j: &AssetBrief, r: &AssetBrief) -> bool {
    opt_eq_ci_if_both(&j.camera_model, &r.camera_model)
        && opt_serial_eq_if_both(&j.camera_serial, &r.camera_serial)
        && opt_subsec_eq_if_both(&j.captured_subsec, &r.captured_subsec)
        && !has_conflicting_camera_frame_stems(
            j.files.iter().map(|f| f.file_stem.as_str()),
            r.files.iter().map(|f| f.file_stem.as_str()),
        )
}

pub(super) fn stems_related_bidirectional(cand: &AssetBrief, anc: &AssetBrief) -> bool {
    cand.files.iter().any(|cf| {
        anc.files.iter().any(|af| {
            derivative_stem_matches(&cf.file_stem, &af.file_stem)
                || derivative_stem_matches(&af.file_stem, &cf.file_stem)
        })
    })
}
