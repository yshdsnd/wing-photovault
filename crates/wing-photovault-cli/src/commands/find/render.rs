use anyhow::Result;
use serde::Serialize;
use wing_photovault_core::diagnose::FileDiagnosticReport;
use wing_photovault_db::{FileDetailRow, FindRow};

use crate::common::{fmt_vault_path, format_resolution, human_bytes};
use crate::ui;

#[derive(Debug, Clone, Serialize)]
pub(crate) struct FindDetailItem {
    #[serde(flatten)]
    pub(crate) file: FindRow,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) detail: Option<FileDetailRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) diagnosis: Option<FileDiagnosticReport>,
}

#[derive(Serialize)]
struct FindPageEnvelope<'a, T: Serialize> {
    items: &'a [T],
    has_more: bool,
    next_cursor: Option<&'a str>,
}

pub(super) fn emit_page_json<T: Serialize>(
    items: &[T],
    has_more: bool,
    next_cursor: Option<&str>,
    page_info: bool,
) -> Result<()> {
    if page_info {
        crate::common::print_json(&FindPageEnvelope {
            items,
            has_more,
            next_cursor,
        })
    } else {
        crate::common::print_json(items)
    }
}

pub(super) fn emit_page_jsonl<T: Serialize>(
    items: &[T],
    next_cursor: Option<&str>,
) -> Result<()> {
    crate::common::print_json_lines(items)?;
    if let Some(next) = next_cursor {
        eprintln!("next_cursor={next}");
    }
    Ok(())
}

pub(super) fn format_row_metric(row: &FindRow) -> String {
    let is_video = matches!(
        row.format.to_ascii_lowercase().as_str(),
        "mp4" | "mov" | "m4v" | "avi" | "mts" | "m2ts" | "mkv" | "wmv" | "3gp"
    );
    if is_video {
        if let Some(ms) = row.duration_ms {
            format!("{:.1}s", ms as f64 / 1000.0)
        } else {
            "-".to_string()
        }
    } else if let Some(iso) = row.iso {
        format!("ISO{iso}")
    } else if let Some(ms) = row.duration_ms {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        "-".to_string()
    }
}

/// Renders `--details` / `--diagnose` items into the pager.
/// Returns `Ok(false)` when the user quits the pager early.
pub(super) fn render_detail_items_text(
    pager: &mut ui::Pager,
    detailed_items: &[FindDetailItem],
    shown_total: &mut usize,
) -> Result<bool> {
    if detailed_items.is_empty() && *shown_total == 0 {
        pager.line("No matching files.")?;
    }
    for item in detailed_items {
        let r = &item.file;
        let vault_path = fmt_vault_path(&r.storage_id, &r.rel_path);
        let health_badge = item
            .diagnosis
            .as_ref()
            .map(|d| format!("{} ", ui::badge(d.verdict.as_badge())))
            .unwrap_or_default();
        let asset_str = r
            .asset_id
            .map(|a| a.to_string())
            .unwrap_or_else(|| "-".to_string());
        if !pager.line(format!("{health_badge}{}", ui::path(&vault_path)))? {
            return Ok(false);
        }
        if !pager.line(ui::dim(&format!(
            "  id       : file_id={}  asset_id={}  role={}  presence={}",
            r.file_id, asset_str, r.role, r.presence
        )))? {
            return Ok(false);
        }
        if let Some(ref fp) = r.full_path {
            if !pager.line(ui::dim(&format!("  disk     : {fp}")))? {
                return Ok(false);
            }
        }
        let res_str = item
            .detail
            .as_ref()
            .and_then(|d| format_resolution(d.width, d.height))
            .unwrap_or_else(|| "-".to_string());
        if !pager.line(format!(
            "  size     : {} ({} bytes)  format={}  res={}",
            human_bytes(r.byte_size.max(0) as u64),
            r.byte_size,
            r.format,
            res_str
        ))? {
            return Ok(false);
        }
        if !pager.line(format!(
            "  capture  : {}  {}  {}",
            r.captured_at.as_deref().unwrap_or("-"),
            r.camera_model.as_deref().unwrap_or("-"),
            r.lens_model.as_deref().unwrap_or("-"),
        ))? {
            return Ok(false);
        }
        if !pager.line(ui::dim(&format!(
            "  exposure : focal={}  f={}  ss={}  iso={}",
            r.focal_length_mm
                .map(|f| format!("{f:.0}mm"))
                .unwrap_or_else(|| "-".to_string()),
            r.f_number
                .map(|f| format!("f/{f:.1}"))
                .unwrap_or_else(|| "-".to_string()),
            r.shutter_speed_str.as_deref().unwrap_or("-"),
            r.iso
                .map(|i| i.to_string())
                .unwrap_or_else(|| "-".to_string()),
        )))? {
            return Ok(false);
        }
        if let Some(d) = &item.detail {
            let hash_str = match (&d.hash_algo, &d.hash_hex) {
                (Some(a), Some(h)) => format!("{a}:{h}"),
                _ => "-".to_string(),
            };
            if !pager.line(ui::dim(&format!(
                "  hash     : {}  verified={}",
                hash_str,
                d.last_verified_at.as_deref().unwrap_or("never")
            )))? {
                return Ok(false);
            }
            if !d.copies.is_empty() {
                if !pager.line(format!("  copies({}):", d.copies.len()))? {
                    return Ok(false);
                }
                for c in &d.copies {
                    if !pager.line(ui::dim(&format!(
                        "    - {} ({})",
                        fmt_vault_path(&c.storage_id, &c.rel_path),
                        c.role
                    )))? {
                        return Ok(false);
                    }
                }
            }
        }
        if let Some(diag) = &item.diagnosis {
            let fmt_s = diag
                .format_ok
                .map(|b| if b { "ok" } else { "NG" })
                .unwrap_or("-");
            let exif_s = diag
                .exif_ok
                .map(|b| if b { "ok" } else { "NG" })
                .unwrap_or("-");
            let hash_s = diag
                .hash_matches
                .map(|b| if b { "match" } else { "MISMATCH" })
                .unwrap_or("-");
            if !pager.line(format!(
                "  diagnose : verdict={}  format={}  exif={}  hash={}  zero_head={}  zero_tail={}",
                diag.verdict.as_badge(),
                fmt_s,
                exif_s,
                hash_s,
                diag.zero_filled_head,
                diag.zero_filled_tail
            ))? {
                return Ok(false);
            }
            for issue in &diag.issues {
                if !pager.line(ui::err(&format!("    ! {issue}")))? {
                    return Ok(false);
                }
            }
        }
        *shown_total += 1;
    }
    Ok(true)
}

/// Renders standard find rows into the pager.
/// Returns `Ok(false)` when the user quits the pager early.
pub(super) fn render_summary_rows_text(
    pager: &mut ui::Pager,
    items: &[FindRow],
    full_path: bool,
    shown_total: &mut usize,
) -> Result<bool> {
    for r in items {
        let metric = format_row_metric(r);
        let role_tag = match r.role.as_str() {
            "exported" => format!(" {}", ui::badge("exported")),
            "sidecar" => format!(" {}", ui::badge("sidecar")),
            _ => String::new(),
        };
        let presence_tag = match r.presence.as_str() {
            "present" => String::new(),
            "missing" => format!(" {}", ui::badge("missing")),
            "corrupted" => format!(" {}", ui::badge("corrupted")),
            _ => String::new(),
        };
        let display_path = if full_path {
            r.full_path
                .clone()
                .unwrap_or_else(|| fmt_vault_path(&r.storage_id, &r.rel_path))
        } else {
            fmt_vault_path(&r.storage_id, &r.rel_path)
        };
        let id_col = ui::accent(&format!("#{:<7}", r.file_id));
        if !pager.line(format!(
            "{id_col} {}{}{}",
            ui::path(&display_path),
            role_tag,
            presence_tag
        ))? {
            return Ok(false);
        }
        let meta_line = format!(
            "         {}  {:<4}  {:>8}  {:<7}  {}",
            r.captured_at.as_deref().unwrap_or("-"),
            r.format,
            human_bytes(r.byte_size.max(0) as u64),
            metric,
            r.camera_model.as_deref().unwrap_or("-"),
        );
        if !pager.line(ui::dim(&meta_line))? {
            return Ok(false);
        }
        *shown_total += 1;
    }
    Ok(true)
}
