use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::Serialize;
use wing_photovault_core::config::Config;
use wing_photovault_core::copy::{
    safe_join_rel_path, verified_copy_file, CopyStatus, VerifiedCopyResult,
};
use wing_photovault_core::model::HashAlgorithm;
use wing_photovault_db::{CopyCandidateRow, Database, FindRow};

use crate::cli::OutputFormat;
use crate::common::{fmt_vault_path, human_bytes};
use crate::ui;

use super::enrich::build_storage_roots;

#[derive(Serialize)]
struct CopyToReport {
    dry_run: bool,
    dest_dir: String,
    with_companions: bool,
    flat: bool,
    planned_files: usize,
    copied: usize,
    would_copy: usize,
    skipped_identical: usize,
    conflicts: usize,
    missing_sources: usize,
    failed: usize,
    bytes_copied_or_planned: u64,
    items: Vec<VerifiedCopyResult>,
}

/// Preflight destination directory check (Fail Closed in both dry-run and apply):
/// refuse if `dest_dir` or any existing ancestor is a non-directory (e.g. a regular file or symlink).
pub(super) fn preflight_copy_dest_dir(dest_dir: &Path) -> Result<()> {
    let mut probe = Some(dest_dir);
    while let Some(p) = probe {
        match std::fs::symlink_metadata(p) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    anyhow::bail!(
                        "--copy-to destination '{}' is invalid: '{}' already exists as a non-directory or symlink (Fail Closed)",
                        dest_dir.display(),
                        p.display()
                    );
                }
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                probe = p.parent().filter(|parent| !parent.as_os_str().is_empty());
            }
            Err(err) => {
                anyhow::bail!(
                    "failed to inspect --copy-to destination '{}' (at '{}'): {err}",
                    dest_dir.display(),
                    p.display()
                );
            }
        }
    }
    Ok(())
}

/// Deduplicate by content_id (preferring an existing local/higher-tier copy over an offline/NAS one).
pub(super) fn select_copy_candidates<'a>(
    candidates: &'a [CopyCandidateRow],
    storage_roots: &HashMap<&str, &Path>,
) -> Vec<&'a CopyCandidateRow> {
    let mut by_content: BTreeMap<i64, Vec<&CopyCandidateRow>> = BTreeMap::new();
    let mut no_content: Vec<&CopyCandidateRow> = Vec::new();
    for c in candidates {
        if let Some(cid) = c.content_id {
            by_content.entry(cid).or_default().push(c);
        } else {
            no_content.push(c);
        }
    }

    let mut chosen: Vec<&CopyCandidateRow> = Vec::new();
    for (_cid, group) in by_content {
        // Pick first copy whose source root is configured and file exists on disk; otherwise fallback to first.
        let picked = group
            .iter()
            .copied()
            .find(|c| {
                storage_roots
                    .get(c.storage_id.as_str())
                    .and_then(|root| safe_join_rel_path(root, &c.rel_path, false).ok())
                    .is_some_and(|p| p.is_file())
            })
            .unwrap_or(group[0]);
        chosen.push(picked);
    }
    chosen.extend(no_content);
    chosen
}

fn build_copy_to_report(
    dest_dir: &Path,
    with_companions: bool,
    flat: bool,
    dry_run: bool,
    items: Vec<VerifiedCopyResult>,
) -> CopyToReport {
    let copied = items
        .iter()
        .filter(|i| i.status == CopyStatus::Copied)
        .count();
    let would_copy = items
        .iter()
        .filter(|i| i.status == CopyStatus::WouldCopy)
        .count();
    let skipped_identical = items
        .iter()
        .filter(|i| i.status == CopyStatus::SkippedIdentical)
        .count();
    let conflicts = items
        .iter()
        .filter(|i| i.status == CopyStatus::ConflictDifferentContent)
        .count();
    let missing_sources = items
        .iter()
        .filter(|i| i.status == CopyStatus::MissingSource)
        .count();
    let failed = items
        .iter()
        .filter(|i| i.status == CopyStatus::Failed)
        .count();
    let bytes_copied_or_planned: u64 = items
        .iter()
        .filter(|i| matches!(i.status, CopyStatus::Copied | CopyStatus::WouldCopy))
        .map(|i| i.byte_size)
        .sum();

    CopyToReport {
        dry_run,
        dest_dir: dest_dir.to_string_lossy().into_owned(),
        with_companions,
        flat,
        planned_files: items.len(),
        copied,
        would_copy,
        skipped_identical,
        conflicts,
        missing_sources,
        failed,
        bytes_copied_or_planned,
        items,
    }
}

fn render_copy_to_report(report: &CopyToReport, format: OutputFormat) -> Result<()> {
    match format {
        OutputFormat::Json => {
            crate::common::print_json(report)?;
        }
        OutputFormat::Jsonl => crate::common::print_json_lines(&report.items)?,
        OutputFormat::Text => {
            let mut pager = ui::Pager::new();
            let prefix = if report.dry_run {
                format!("{} ", ui::badge("dry-run"))
            } else {
                String::new()
            };
            pager.line(format!(
                "{prefix}{}  ({})",
                ui::header(&format!("Copy-to {}", report.dest_dir)),
                human_bytes(report.bytes_copied_or_planned)
            ))?;
            pager.line(ui::dim(&format!(
                "  planned={}  copied={}  would_copy={}  skipped={}  conflicts={}  missing={}  failed={}",
                report.planned_files,
                report.copied,
                report.would_copy,
                report.skipped_identical,
                report.conflicts,
                report.missing_sources,
                report.failed,
            )))?;
            for item in &report.items {
                let tag = match item.status {
                    CopyStatus::WouldCopy => "would-copy",
                    CopyStatus::Copied => "copied",
                    CopyStatus::SkippedIdentical => "skipped",
                    CopyStatus::ConflictDifferentContent => "CONFLICT",
                    CopyStatus::MissingSource => "MISSING",
                    CopyStatus::Failed => "FAILED",
                };
                if !pager.line(format!(
                    "  - {} {}",
                    ui::badge_padded(tag, 10),
                    ui::path(&item.src_path)
                ))? {
                    break;
                }
                if !pager.line(ui::dim(&format!("      -> {}", item.dst_path)))? {
                    break;
                }
                if let Some(detail) = &item.detail {
                    if !pager.line(ui::dim(&format!("      — {detail}")))? {
                        break;
                    }
                }
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_verified_copy_to(
    cfg: &Config,
    db: &Database,
    matched_rows: &[FindRow],
    dest_dir: &Path,
    with_companions: bool,
    flat: bool,
    unique_names: bool,
    name_prefix: Option<&str>,
    dry_run: bool,
    format: OutputFormat,
) -> Result<()> {
    preflight_copy_dest_dir(dest_dir)?;

    let resolved_prefix = if unique_names {
        match name_prefix {
            Some(raw) => wing_photovault_core::copy::sanitize_work_copy_prefix(raw)
                .map_err(|msg| anyhow::anyhow!(msg))?,
            None => "WPV".to_string(),
        }
    } else {
        "WPV".to_string()
    };
    let storage_roots = build_storage_roots(cfg);
    let candidates = db.resolve_copy_candidates(matched_rows, with_companions)?;
    let chosen = select_copy_candidates(&candidates, &storage_roots);

    let mut planned_dsts: HashSet<PathBuf> = HashSet::new();
    let mut items: Vec<VerifiedCopyResult> = Vec::new();

    for c in chosen {
        let effective_rel = if unique_names {
            wing_photovault_core::copy::apply_unique_work_copy_rel_path_with_prefix(
                &c.rel_path,
                c.asset_id,
                c.file_id,
                &resolved_prefix,
            )
        } else {
            c.rel_path.clone()
        };
        let dst = match safe_join_rel_path(dest_dir, &effective_rel, flat) {
            Ok(p) => p,
            Err(err) => {
                items.push(VerifiedCopyResult {
                    src_path: fmt_vault_path(&c.storage_id, &c.rel_path),
                    dst_path: dest_dir.to_string_lossy().into_owned(),
                    byte_size: c.byte_size.max(0) as u64,
                    status: CopyStatus::Failed,
                    hash_hex: None,
                    detail: Some(err),
                });
                continue;
            }
        };

        // Guard against two distinct files mapping to the same destination (e.g. under --flat)
        if !planned_dsts.insert(dst.clone()) {
            items.push(VerifiedCopyResult {
                src_path: format!("{}:{}", c.storage_id, c.rel_path),
                dst_path: dst.to_string_lossy().into_owned(),
                byte_size: c.byte_size.max(0) as u64,
                status: CopyStatus::ConflictDifferentContent,
                hash_hex: None,
                detail: Some(
                    "multiple matched files map to the same destination path (refusing overwrite)"
                        .into(),
                ),
            });
            continue;
        }

        let Some(root) = storage_roots.get(c.storage_id.as_str()) else {
            items.push(VerifiedCopyResult {
                src_path: format!("{}:{}", c.storage_id, c.rel_path),
                dst_path: dst.to_string_lossy().into_owned(),
                byte_size: c.byte_size.max(0) as u64,
                status: CopyStatus::MissingSource,
                hash_hex: None,
                detail: Some(format!(
                    "storage '{}' is not configured with a local/UNC root in config",
                    c.storage_id
                )),
            });
            continue;
        };

        let src = match safe_join_rel_path(root, &c.rel_path, false) {
            Ok(p) => p,
            Err(err) => {
                items.push(VerifiedCopyResult {
                    src_path: fmt_vault_path(&c.storage_id, &c.rel_path),
                    dst_path: dst.to_string_lossy().into_owned(),
                    byte_size: c.byte_size.max(0) as u64,
                    status: CopyStatus::Failed,
                    hash_hex: None,
                    detail: Some(err),
                });
                continue;
            }
        };

        let algo = match c.hash_algo.as_str() {
            "sha256" => HashAlgorithm::Sha256,
            _ => HashAlgorithm::Blake3,
        };
        let res = verified_copy_file(&src, &dst, algo, c.hash_hex.as_deref(), dry_run);
        items.push(res);
    }

    let report = build_copy_to_report(dest_dir, with_companions, flat, dry_run, items);
    render_copy_to_report(&report, format)?;

    if !report.dry_run
        && (report.failed > 0 || report.conflicts > 0 || report.missing_sources > 0)
    {
        anyhow::bail!(
            "find --copy-to finished with unresolved issues: conflicts={}, missing={}, failed={} (copied={}; see report above)",
            report.conflicts,
            report.missing_sources,
            report.failed,
            report.copied
        );
    }

    Ok(())
}
