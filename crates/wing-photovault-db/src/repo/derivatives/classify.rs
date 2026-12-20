use std::collections::HashMap;

use rusqlite::Connection;

use super::matching::is_enhanced_dng_stem;
use crate::error::DbResult;

#[derive(Debug, Clone)]
pub(super) struct FileBrief {
    pub(super) file_id: i64,
    pub(super) storage_id: String,
    pub(super) rel_path: String,
    pub(super) file_stem: String,
    pub(super) format: String,
    pub(super) media_kind: String,
    pub(super) byte_size: i64,
}

#[derive(Debug, Clone)]
pub(super) struct AssetBrief {
    pub(super) asset_id: i64,
    pub(super) captured_at: String,
    pub(super) captured_subsec: Option<String>,
    pub(super) camera_model: Option<String>,
    pub(super) camera_serial: Option<String>,
    pub(super) focal_length_mm: Option<f64>,
    pub(super) f_number: Option<f64>,
    pub(super) shutter_speed_str: Option<String>,
    pub(super) iso: Option<i64>,
    pub(super) pixel_area: i64,
    pub(super) duration_ms: Option<i64>,
    pub(super) has_curation: bool,
    pub(super) has_raw: bool,
    pub(super) has_jpeg: bool,
    pub(super) has_video: bool,
    pub(super) files: Vec<FileBrief>,
}

pub(super) struct ClassifiedCandidates {
    pub(super) raw_by_ts: HashMap<String, Vec<AssetBrief>>,
    pub(super) jpg_only: Vec<AssetBrief>,
    pub(super) video_only: Vec<AssetBrief>,
}

pub(super) fn is_valid_captured_at(ts: &str) -> bool {
    ts.len() >= 19 && &ts[..4] >= "1970" && &ts[..4] <= "2999"
}

pub(super) fn primary_path(a: &AssetBrief) -> String {
    a.files
        .iter()
        .find(|f| f.media_kind == "raw")
        .or_else(|| a.files.first())
        .map(|f| f.rel_path.clone())
        .unwrap_or_default()
}

pub(super) fn load_and_classify(
    conn: &Connection,
    files_sql: &str,
) -> DbResult<ClassifiedCandidates> {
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

    Ok(ClassifiedCandidates {
        raw_by_ts,
        jpg_only,
        video_only,
    })
}
