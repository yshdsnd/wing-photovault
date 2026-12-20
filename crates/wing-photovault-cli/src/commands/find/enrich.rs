use std::collections::HashMap;
use std::path::Path;

use anyhow::Result;
use wing_photovault_core::config::Config;
use wing_photovault_core::copy::safe_join_rel_path;
use wing_photovault_core::diagnose::{
    diagnose_file_on_disk, FileDiagnosticReport, FileHealthVerdict,
};
use wing_photovault_core::metadata::resolve_focal_length_35mm;
use wing_photovault_core::model::HashAlgorithm;
use wing_photovault_db::{Database, FileDetailRow, FindRow};

use crate::cli::OutputFormat;
use crate::common::{parse_hash_algo_str, start_spinner};

use super::render::FindDetailItem;

pub(super) fn build_storage_roots(cfg: &Config) -> HashMap<&str, &Path> {
    cfg.storages
        .iter()
        .map(|s| (s.id.as_str(), s.root.as_path()))
        .collect()
}

pub(super) fn enrich_find_rows(
    items: &mut [FindRow],
    storage_roots: &HashMap<&str, &Path>,
    camera_crop_factors: &HashMap<String, f64>,
) {
    for row in items {
        if let Some(root) = storage_roots.get(row.storage_id.as_str()) {
            let mut full = root.to_path_buf();
            for seg in row.rel_path.split('/').filter(|s| !s.is_empty()) {
                full.push(seg);
            }
            row.full_path = Some(full.to_string_lossy().into_owned());
        }
        if let Some(fl) = row.focal_length_mm {
            if let Some(res) = resolve_focal_length_35mm(
                fl,
                row.focal_length_35mm,
                row.camera_model.as_deref(),
                camera_crop_factors,
            ) {
                row.focal_length_35mm = Some((res.focal_35mm * 10.0).round() / 10.0);
            }
        }
    }
}

fn empty_diagnostic_report(verdict: FileHealthVerdict, issue: String) -> FileDiagnosticReport {
    FileDiagnosticReport {
        verdict,
        exists: false,
        disk_bytes: None,
        size_matches: None,
        hash_matches: None,
        actual_hash: None,
        format_ok: None,
        exif_ok: None,
        zero_filled_head: false,
        zero_filled_tail: false,
        issues: vec![issue],
    }
}

pub(super) fn diagnose_find_row(
    row: &FindRow,
    detail: Option<&FileDetailRow>,
    storage_roots: &HashMap<&str, &Path>,
) -> FileDiagnosticReport {
    match storage_roots.get(row.storage_id.as_str()).copied() {
        None => empty_diagnostic_report(
            FileHealthVerdict::Offline,
            format!("storage '{}' is not configured", row.storage_id),
        ),
        Some(root) if !root.is_dir() => empty_diagnostic_report(
            FileHealthVerdict::Offline,
            format!(
                "storage '{}' is offline/inaccessible ({})",
                row.storage_id,
                root.display()
            ),
        ),
        Some(root) => match safe_join_rel_path(root, &row.rel_path, false) {
            Ok(abs) => {
                let exp_hash = detail.and_then(|d| {
                    let hex = d.hash_hex.as_deref()?;
                    let algo = d
                        .hash_algo
                        .as_deref()
                        .map(parse_hash_algo_str)
                        .unwrap_or(HashAlgorithm::Blake3);
                    Some((algo, hex))
                });
                diagnose_file_on_disk(&abs, Some(row.byte_size.max(0) as u64), exp_hash, true)
            }
            Err(err) => empty_diagnostic_report(FileHealthVerdict::Unreadable, err),
        },
    }
}

pub(super) fn build_detail_items(
    db: &Database,
    rows: Vec<FindRow>,
    storage_roots: &HashMap<&str, &Path>,
    diagnose: bool,
    quiet: bool,
    format: OutputFormat,
) -> Result<Vec<FindDetailItem>> {
    let file_ids: Vec<i64> = rows.iter().map(|r| r.file_id).collect();
    let detail_map = db.get_file_details_batch(&file_ids)?;
    let sp = if diagnose {
        Some(start_spinner(
            quiet || !matches!(format, OutputFormat::Text),
            &format!("ヒットした {} 件の実ファイルを診断中...", rows.len()),
        ))
    } else {
        None
    };

    let mut detailed_items: Vec<FindDetailItem> = Vec::with_capacity(rows.len());
    for row in rows {
        let detail = detail_map.get(&row.file_id).cloned();
        let diagnosis = if diagnose {
            Some(diagnose_find_row(&row, detail.as_ref(), storage_roots))
        } else {
            None
        };
        detailed_items.push(FindDetailItem {
            file: row,
            detail,
            diagnosis,
        });
    }
    if let Some(s) = sp {
        s.finish_and_clear();
    }
    Ok(detailed_items)
}
