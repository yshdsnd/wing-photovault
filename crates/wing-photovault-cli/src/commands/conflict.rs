use crate::cli::*;
use crate::common::*;
use crate::trash::*;
use crate::ui;
use crate::ux;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use serde::Serialize;
use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::copy::{
    safe_join_rel_path, verified_copy_file, CopyStatus,
};
use wing_photovault_core::diagnose::{
    diagnose_file_on_disk, first_diff_offset_bounded, FileDiagnosticReport, FileHealthVerdict,
};
use wing_photovault_core::hashing::hash_file;
use wing_photovault_core::model::{
    current_host_os, is_sidecar_extension, BackupMode, HashAlgorithm, StorageTier,
};
use wing_photovault_core::platform::{
    QUARANTINE_DIR_NAME, TRASH_DIR_NAME,
};
use wing_photovault_core::volume::{verify_volume_identity, VolumeCheck};
use wing_photovault_db::{
    Database, JournalEntryInput, QuarantineRecordInput, TrashRecordInput,
};

#[derive(Debug, Serialize)]
pub(crate) struct ResolveConflictReport {
    pub(crate) dry_run: bool,
    pub(crate) mode: ResolveConflictMode,
    pub(crate) src_storage_id: String,
    pub(crate) src_rel_path: String,
    pub(crate) src_byte_size: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) src_resolution: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) dst_storage_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) dst_rel_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) dst_byte_size: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) dst_resolution: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) quarantine_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) quarantine_record_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) renamed_rel_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) resolved_journal_id: Option<i64>,
}

pub(crate) fn build_renamed_rel_path(rel_path: &str, suffix: &str) -> Result<(String, String, String)> {
    let clean_suffix = suffix.trim();
    if clean_suffix.is_empty()
        || clean_suffix.len() > 40
        || !clean_suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        anyhow::bail!(
            "invalid --suffix '{}': must be 1..=40 ASCII alphanumeric, '_', or '-' characters",
            suffix
        );
    }
    let normalized = rel_path.replace('\\', "/");
    let (parent, file_name) = match normalized.rfind('/') {
        Some(idx) => (&normalized[..idx], &normalized[idx + 1..]),
        None => ("", normalized.as_str()),
    };
    if file_name.is_empty() {
        anyhow::bail!("invalid relative path '{}': missing filename", rel_path);
    }

    // Preserve double extensions such as `IMG_0001.CR3.xmp`
    let (stem, ext_part) = match file_name.rfind('.') {
        Some(dot) if dot > 0 => {
            let ext1 = &file_name[dot + 1..];
            let base1 = &file_name[..dot];
            if is_sidecar_extension(&ext1.to_ascii_lowercase()) {
                if let Some(dot2) = base1.rfind('.') {
                    if dot2 > 0 {
                        (&base1[..dot2], &file_name[dot2..])
                    } else {
                        (base1, &file_name[dot..])
                    }
                } else {
                    (base1, &file_name[dot..])
                }
            } else {
                (base1, &file_name[dot..])
            }
        }
        _ => (file_name, ""),
    };

    let new_stem = format!("{stem}{clean_suffix}");
    let new_file_name = format!("{new_stem}{ext_part}");
    let new_rel_path = if parent.is_empty() {
        new_file_name.clone()
    } else {
        format!("{parent}/{new_file_name}")
    };
    Ok((new_rel_path, new_file_name, new_stem))
}

pub(crate) fn format_resolution(w: Option<i64>, h: Option<i64>) -> Option<String> {
    match (w, h) {
        (Some(w), Some(h)) if w > 0 && h > 0 => Some(format!("{w}x{h}")),
        _ => None,
    }
}


#[derive(Debug, Serialize)]
pub(crate) struct ConflictListPairSummary {
    pub(crate) src_storage_id: String,
    pub(crate) dst_storage_id: String,
    pub(crate) total_conflicts: usize,
    pub(crate) smaller_src_count: usize,
    pub(crate) non_smaller_src_count: usize,
}

#[derive(Debug, Serialize)]
pub(crate) struct ConflictListFolderSummary {
    pub(crate) src_storage_id: String,
    pub(crate) dst_storage_id: String,
    pub(crate) folder: String,
    pub(crate) total_conflicts: usize,
    pub(crate) smaller_src_count: usize,
    pub(crate) non_smaller_src_count: usize,
}

#[derive(Debug, Serialize)]
pub(crate) struct ConflictListItem {
    pub(crate) src_storage_id: String,
    pub(crate) dst_storage_id: String,
    pub(crate) rel_path: String,
    pub(crate) src_byte_size: i64,
    pub(crate) dst_byte_size: i64,
    pub(crate) src_copies: u64,
    pub(crate) dst_copies: u64,
    pub(crate) src_missing_exif: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) src_resolution: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) dst_resolution: Option<String>,
    pub(crate) src_smaller_than_dst: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) diagnosis: Option<ConflictPairDiagnosis>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ConflictPairDiagnosis {
    pub(crate) verdict: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) first_diff_offset: Option<u64>,
    pub(crate) src_verdict: FileHealthVerdict,
    pub(crate) dst_verdict: FileHealthVerdict,
    pub(crate) src_issues: Vec<String>,
    pub(crate) dst_issues: Vec<String>,
    pub(crate) recommended_action: String,
}

const CONFLICT_DIAG_DIFF_SCAN_CAP_BYTES: u64 = 4 * 1024 * 1024;

pub(crate) fn diagnose_conflict_pair(
    cfg: &Config,
    src: &wing_photovault_db::ConflictFileDetail,
    dst: &wing_photovault_db::ConflictFileDetail,
) -> ConflictPairDiagnosis {
    let storage_map: std::collections::HashMap<&str, &StorageConfig> =
        cfg.storages.iter().map(|s| (s.id.as_str(), s)).collect();
    let mut online_cache: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    diagnose_conflict_pair_cached(&storage_map, &mut online_cache, src, dst)
}

fn diagnose_conflict_pair_cached(
    storage_map: &std::collections::HashMap<&str, &StorageConfig>,
    online_cache: &mut std::collections::HashMap<String, bool>,
    src: &wing_photovault_db::ConflictFileDetail,
    dst: &wing_photovault_db::ConflictFileDetail,
) -> ConflictPairDiagnosis {
    let mut inspect_side = |side: &wing_photovault_db::ConflictFileDetail| -> (Option<PathBuf>, FileDiagnosticReport) {
        let Some(&st) = storage_map.get(side.storage_id.as_str()) else {
            return (
                None,
                FileDiagnosticReport {
                    verdict: FileHealthVerdict::Offline,
                    exists: false,
                    disk_bytes: None,
                    size_matches: None,
                    hash_matches: None,
                    actual_hash: None,
                    format_ok: None,
                    exif_ok: None,
                    zero_filled_head: false,
                    zero_filled_tail: false,
                    issues: vec![format!("storage '{}' is not configured", side.storage_id)],
                },
            );
        };
        let is_online = *online_cache
            .entry(st.id.clone())
            .or_insert_with(|| st.root.is_dir());
        if !is_online {
            return (
                None,
                FileDiagnosticReport {
                    verdict: FileHealthVerdict::Offline,
                    exists: false,
                    disk_bytes: None,
                    size_matches: None,
                    hash_matches: None,
                    actual_hash: None,
                    format_ok: None,
                    exif_ok: None,
                    zero_filled_head: false,
                    zero_filled_tail: false,
                    issues: vec![format!("storage '{}' is offline", side.storage_id)],
                },
            );
        }
        match safe_join_rel_path(&st.root, &side.rel_path, false) {
            Ok(abs) => {
                let exp_hash = side.hash_hex.as_deref().map(|h| {
                    let algo = side
                        .hash_algo
                        .as_deref()
                        .map(parse_hash_algo_str)
                        .unwrap_or(HashAlgorithm::Blake3);
                    (algo, h)
                });
                let rep = diagnose_file_on_disk(
                    &abs,
                    Some(side.byte_size.max(0) as u64),
                    exp_hash,
                    false,
                );
                (Some(abs), rep)
            }
            Err(err) => (
                None,
                FileDiagnosticReport {
                    verdict: FileHealthVerdict::Unreadable,
                    exists: false,
                    disk_bytes: None,
                    size_matches: None,
                    hash_matches: None,
                    actual_hash: None,
                    format_ok: None,
                    exif_ok: None,
                    zero_filled_head: false,
                    zero_filled_tail: false,
                    issues: vec![err],
                },
            ),
        }
    };

    let (src_abs, src_diag) = inspect_side(src);
    let (dst_abs, dst_diag) = inspect_side(dst);

    let diff_off = match (&src_abs, &dst_abs) {
        (Some(a), Some(b)) if src_diag.exists && dst_diag.exists => {
            first_diff_offset_bounded(a, b, CONFLICT_DIAG_DIFF_SCAN_CAP_BYTES)
                .ok()
                .flatten()
        }
        _ => None,
    };

    let src_bad = matches!(
        src_diag.verdict,
        FileHealthVerdict::Corrupt | FileHealthVerdict::HashMismatch
    );
    let dst_bad = matches!(
        dst_diag.verdict,
        FileHealthVerdict::Corrupt | FileHealthVerdict::HashMismatch
    );
    let any_offline = matches!(
        src_diag.verdict,
        FileHealthVerdict::Offline | FileHealthVerdict::Missing | FileHealthVerdict::Unreadable
    ) || matches!(
        dst_diag.verdict,
        FileHealthVerdict::Offline | FileHealthVerdict::Missing | FileHealthVerdict::Unreadable
    );

    let (verdict, recommended_action) = if any_offline {
        (
            "OFFLINE/MISSING",
            "bring both storages online and re-run `wingpv conflict --diagnose`".to_string(),
        )
    } else if src_bad && !dst_bad {
        (
            "SRC CORRUPT",
            format!(
                "wingpv conflict {} --backup {} --resolve use-backup --allow-larger-src -n  (or --resolve trash --allow-last-copy -n)",
                fmt_vault_path(&src.storage_id, &src.rel_path),
                dst.storage_id
            ),
        )
    } else if dst_bad && !src_bad {
        (
            "BAK CORRUPT",
            "DO NOT use-backup (backup copy appears corrupt; inspect backup storage)".to_string(),
        )
    } else if src_bad && dst_bad {
        (
            "BOTH CORRUPT",
            "both copies failed structural check; inspect other backups before modifying".to_string(),
        )
    } else if src.byte_size < dst.byte_size {
        (
            "RESIZED/SHRUNK",
            format!(
                "wingpv conflict {} --backup {} --resolve use-backup -n",
                fmt_vault_path(&src.storage_id, &src.rel_path),
                dst.storage_id
            ),
        )
    } else {
        (
            "BOTH VALID (DIFF)",
            format!(
                "inspect visually, then `--resolve rename` or `--resolve quarantine` (src={})",
                fmt_vault_path(&src.storage_id, &src.rel_path)
            ),
        )
    };

    ConflictPairDiagnosis {
        verdict: verdict.to_string(),
        first_diff_offset: diff_off,
        src_verdict: src_diag.verdict,
        dst_verdict: dst_diag.verdict,
        src_issues: src_diag.issues,
        dst_issues: dst_diag.issues,
        recommended_action,
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct ConflictListReport {
    pub(crate) total_conflicts: usize,
    pub(crate) smaller_src_count: usize,
    pub(crate) non_smaller_src_count: usize,
    pub(crate) by_pair: Vec<ConflictListPairSummary>,
    pub(crate) by_folder: Vec<ConflictListFolderSummary>,
    pub(crate) items: Vec<ConflictListItem>,
}

pub(crate) fn managed_non_backup_storage_ids(cfg: &Config) -> Vec<&str> {
    cfg.storages
        .iter()
        .filter(|s| {
            s.allows_mutation()
                && s.tier != StorageTier::Backup
                && s.tier != StorageTier::Quarantine
                && s.backup_mode == BackupMode::None
        })
        .map(|s| s.id.as_str())
        .collect()
}

pub(crate) fn cmd_conflict(
    config_path: &Path,
    args: &ConflictArgs,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    if args.list && args.resolve.is_some() {
        anyhow::bail!("cannot combine `--list` and `--resolve`");
    }

    let (resolved_storage, resolved_path) = resolve_storage_and_path_target(
        config_path,
        args.target.as_deref(),
        None,
        None,
    )?;

    let Some(mode) = args.resolve else {
        return cmd_conflict_list(
            config_path,
            resolved_storage.as_deref(),
            resolved_path.as_deref(),
            args.backup.as_deref(),
            args.limit,
            args.diagnose || args.only_corrupt,
            args.only_corrupt,
            quiet,
            format,
        );
    };

    if matches!(
        mode,
        ResolveConflictMode::Quarantine | ResolveConflictMode::Trash
    ) {
        return cmd_conflict_remove_src(
            config_path,
            resolved_storage.as_deref(),
            resolved_path.as_deref(),
            args,
            mode,
            quiet,
            format,
        );
    }

    // Resolve mode: decide single-file vs batch mode
    let path_is_prefix = resolved_path
        .as_deref()
        .map(|p| {
            let norm = p.replace('\\', "/");
            norm.ends_with('/') || norm.ends_with('*')
        })
        .unwrap_or(false);
    let is_single =
        args.journal_id.is_some() || (resolved_path.is_some() && !path_is_prefix);

    if is_single {
        let req = ResolveConflictArgs {
            journal_id: args.journal_id,
            storage: resolved_storage,
            path: resolved_path,
            path_prefix: None,
            all: false,
            from: args.backup.clone(),
            mode,
            suffix: args.suffix.clone(),
            quarantine_to: args.quarantine_dir.clone(),
            allow_larger_src: args.allow_larger_src,
            limit: args.limit,
            dry_run: args.dry_run,
            yes: args.yes,
        };
        return cmd_resolve_conflict(config_path, &req, quiet, format);
    }

    // Batch mode: auto-infer (src_storage, backup_storage) if unambiguous
    let mut src_st = resolved_storage;
    let mut dst_st = args.backup.clone();
    let effective_prefix = resolved_path.as_deref().map(|p| {
        p.replace('\\', "/")
            .trim_end_matches('*')
            .to_string()
    });

    if src_st.is_none() || dst_st.is_none() {
        let cfg = load_config_or_default(config_path)?;
        if !cfg.general.db_path.exists() {
            anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
        }
        let db = Database::open_read_only(&cfg.general.db_path)?;
        let managed_ids: Vec<&str> = match src_st.as_deref() {
            Some(s) => vec![s],
            None => managed_non_backup_storage_ids(&cfg),
        };
        let sp = start_spinner(
            quiet || !matches!(format, OutputFormat::Text),
            "同パス内容衝突をカタログから検索中...",
        );
        let pairs = db.list_all_managed_conflicts(&managed_ids, effective_prefix.as_deref())?;
        sp.finish_and_clear();
        let mut distinct_pairs: std::collections::BTreeSet<(String, String)> =
            std::collections::BTreeSet::new();
        for (s, d) in &pairs {
            if let Some(ref b) = dst_st {
                if &d.storage_id != b {
                    continue;
                }
            }
            distinct_pairs.insert((s.storage_id.clone(), d.storage_id.clone()));
        }
        if distinct_pairs.is_empty() {
            if matches!(format, OutputFormat::Text) {
                println!("No same-path conflicts found matching the specified target.");
            } else {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "total_conflicts": 0,
                        "message": "no same-path conflicts found"
                    }))?
                );
            }
            return Ok(());
        }
        if distinct_pairs.len() > 1 {
            let pair_list: Vec<String> = distinct_pairs
                .iter()
                .map(|(s, d)| format!("{s} <- {d}"))
                .collect();
            anyhow::bail!(
                "multiple storage pairs have conflicts ({}); specify `<storage>` and/or `--backup <backup_storage_id>` to disambiguate (Fail Closed)",
                pair_list.join(", ")
            );
        }
        let (inferred_src, inferred_dst) = distinct_pairs.into_iter().next().unwrap();
        if src_st.is_none() {
            src_st = Some(inferred_src);
        }
        if dst_st.is_none() {
            dst_st = Some(inferred_dst);
        }
    }

    let req = ResolveConflictArgs {
        journal_id: None,
        storage: src_st,
        path: None,
        path_prefix: effective_prefix.clone(),
        all: effective_prefix.is_none(),
        from: dst_st,
        mode,
        suffix: args.suffix.clone(),
        quarantine_to: args.quarantine_dir.clone(),
        allow_larger_src: args.allow_larger_src,
        limit: args.limit,
        dry_run: args.dry_run,
        yes: args.yes,
    };
    cmd_resolve_conflict(config_path, &req, quiet, format)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn cmd_conflict_list(
    config_path: &Path,
    storage_filter: Option<&str>,
    path_prefix: Option<&str>,
    backup_filter: Option<&str>,
    limit: usize,
    diagnose: bool,
    only_corrupt: bool,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }
    let db = Database::open_read_only(&cfg.general.db_path)?;
    let managed_ids: Vec<&str> = match storage_filter {
        Some(s) => vec![s],
        None => managed_non_backup_storage_ids(&cfg),
    };
    let clean_prefix = path_prefix.map(|p| p.replace('\\', "/").trim_end_matches('*').to_string());
    let sp = start_spinner(
        quiet || !matches!(format, OutputFormat::Text),
        "同パス内容衝突をカタログから検索中...",
    );
    let filtered = match (storage_filter, backup_filter) {
        (Some(src), Some(dst)) => {
            db.list_same_path_conflicts(src, dst, clean_prefix.as_deref())?
        }
        _ => {
            let raw_pairs = db.list_all_managed_conflicts(&managed_ids, clean_prefix.as_deref())?;
            raw_pairs
                .into_iter()
                .filter(|(_, d)| backup_filter.map(|b| d.storage_id == b).unwrap_or(true))
                .collect()
        }
    };
    let all_cids: Vec<i64> = filtered
        .iter()
        .flat_map(|(s, d)| [s.content_id, d.content_id].into_iter().flatten())
        .collect::<std::collections::HashSet<i64>>()
        .into_iter()
        .collect();
    let copy_counts = db.count_present_copies_by_content_ids(&all_cids)?;
    sp.finish_and_clear();

    // In Text mode without `--only-corrupt`, only the first `limit` items are displayed in Sample Conflicts,
    // so avoid running slow disk/NAS diagnostics on items that will never be printed (`--limit 0` diagnoses all).
    let diag_budget: usize = if !diagnose {
        0
    } else if matches!(format, OutputFormat::Text) && !only_corrupt && limit > 0 {
        limit.min(filtered.len())
    } else {
        filtered.len()
    };

    let diag_pb = if diag_budget > 0 && !quiet && matches!(format, OutputFormat::Text) {
        let bar = ProgressBar::with_draw_target(
            Some(diag_budget as u64),
            ProgressDrawTarget::stderr(),
        );
        bar.set_style(
            ProgressStyle::with_template(
                "{spinner:.cyan} {msg} [{pos}/{len}] ({elapsed_precise})",
            )
            .unwrap_or_else(|_| ProgressStyle::default_bar()),
        );
        bar.set_message("衝突ペアの実ファイルを診断中...");
        bar.enable_steady_tick(std::time::Duration::from_millis(120));
        bar
    } else {
        ProgressBar::hidden()
    };

    let storage_map: std::collections::HashMap<&str, &StorageConfig> =
        cfg.storages.iter().map(|s| (s.id.as_str(), s)).collect();
    let mut online_cache: std::collections::HashMap<String, bool> = std::collections::HashMap::new();

    let mut pair_map: std::collections::BTreeMap<(String, String), (usize, usize, usize)> =
        std::collections::BTreeMap::new();
    let mut folder_map: std::collections::BTreeMap<(String, String, String), (usize, usize, usize)> =
        std::collections::BTreeMap::new();
    let mut smaller_src_count = 0usize;
    let mut non_smaller_src_count = 0usize;
    let mut items = Vec::with_capacity(filtered.len());

    for (idx, (s, d)) in filtered.iter().enumerate() {
        let diag = if diagnose && idx < diag_budget {
            let res = diagnose_conflict_pair_cached(&storage_map, &mut online_cache, s, d);
            diag_pb.inc(1);
            Some(res)
        } else {
            None
        };
        if only_corrupt
            && diag.as_ref().map(|x| x.verdict.as_str()) != Some("SRC CORRUPT")
        {
            continue;
        }
        let smaller = s.byte_size < d.byte_size;
        if smaller {
            smaller_src_count += 1;
        } else {
            non_smaller_src_count += 1;
        }
        let pe = pair_map
            .entry((s.storage_id.clone(), d.storage_id.clone()))
            .or_insert((0, 0, 0));
        pe.0 += 1;
        if smaller {
            pe.1 += 1;
        } else {
            pe.2 += 1;
        }
        let folder = s
            .rel_path
            .rfind('/')
            .map(|i| format!("{}/", &s.rel_path[..i]))
            .unwrap_or_else(|| "/".to_string());
        let fe = folder_map
            .entry((s.storage_id.clone(), d.storage_id.clone(), folder))
            .or_insert((0, 0, 0));
        fe.0 += 1;
        if smaller {
            fe.1 += 1;
        } else {
            fe.2 += 1;
        }
        let src_copies = s
            .content_id
            .and_then(|c| copy_counts.get(&c).copied())
            .unwrap_or(1);
        let dst_copies = d
            .content_id
            .and_then(|c| copy_counts.get(&c).copied())
            .unwrap_or(1);
        let src_has_exif =
            s.width.is_some() || s.height.is_some() || s.captured_at.is_some() || s.camera_model.is_some();
        let dst_has_exif =
            d.width.is_some() || d.height.is_some() || d.captured_at.is_some() || d.camera_model.is_some();
        items.push(ConflictListItem {
            src_storage_id: s.storage_id.clone(),
            dst_storage_id: d.storage_id.clone(),
            rel_path: s.rel_path.clone(),
            src_byte_size: s.byte_size,
            dst_byte_size: d.byte_size,
            src_copies,
            dst_copies,
            src_missing_exif: !src_has_exif && dst_has_exif,
            src_resolution: format_resolution(s.width, s.height),
            dst_resolution: format_resolution(d.width, d.height),
            src_smaller_than_dst: smaller,
            diagnosis: diag,
        });
    }
    diag_pb.finish_and_clear();

    let by_pair: Vec<ConflictListPairSummary> = pair_map
        .into_iter()
        .map(|((src_storage_id, dst_storage_id), (total, sm, nsm))| ConflictListPairSummary {
            src_storage_id,
            dst_storage_id,
            total_conflicts: total,
            smaller_src_count: sm,
            non_smaller_src_count: nsm,
        })
        .collect();

    let by_folder: Vec<ConflictListFolderSummary> = folder_map
        .into_iter()
        .map(|((src_storage_id, dst_storage_id, folder), (total, sm, nsm))| {
            ConflictListFolderSummary {
                src_storage_id,
                dst_storage_id,
                folder,
                total_conflicts: total,
                smaller_src_count: sm,
                non_smaller_src_count: nsm,
            }
        })
        .collect();

    let report = ConflictListReport {
        total_conflicts: items.len(),
        smaller_src_count,
        non_smaller_src_count,
        by_pair,
        by_folder,
        items,
    };

    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        OutputFormat::Jsonl => {
            for item in &report.items {
                println!("{}", serde_json::to_string(item)?);
            }
        }
        OutputFormat::Text => {
            let mut pager = ui::Pager::new();
            if report.total_conflicts == 0 {
                pager.line("No same-path differing-content conflicts found.")?;
                return Ok(());
            }
            pager.line(format!(
                "{}: total={}  {}",
                ui::header("Same-Path Conflicts"),
                ui::accent(&report.total_conflicts.to_string()),
                ui::dim(&format!(
                    "(src < backup: {}, src >= backup: {})",
                    report.smaller_src_count, report.non_smaller_src_count
                ))
            ))?;
            pager.line(format!("\n{}", ui::section("By Storage Pair:")))?;
            for p in &report.by_pair {
                if !pager.line(format!(
                    "  - {} <- {} : {} conflict(s) {}",
                    ui::path(&p.src_storage_id),
                    ui::path(&p.dst_storage_id),
                    ui::accent(&p.total_conflicts.to_string()),
                    ui::dim(&format!(
                        "(src < backup: {}, src >= backup: {})",
                        p.smaller_src_count, p.non_smaller_src_count
                    ))
                ))? {
                    return Ok(());
                }
            }
            if !report.by_folder.is_empty() {
                pager.line(format!("\n{}", ui::section("By Folder (top 15):")))?;
                let mut sorted_folders: Vec<&ConflictListFolderSummary> =
                    report.by_folder.iter().collect();
                sorted_folders.sort_by(|a, b| {
                    b.total_conflicts
                        .cmp(&a.total_conflicts)
                        .then_with(|| a.folder.cmp(&b.folder))
                });
                for f in sorted_folders.iter().take(15) {
                    if !pager.line(format!(
                        "  - {:>5}  {}",
                        ui::accent(&f.total_conflicts.to_string()),
                        ui::path(&fmt_vault_path(&f.src_storage_id, &f.folder)),
                    ))? {
                        return Ok(());
                    }
                    if !pager.line(ui::dim(&format!(
                        "           backup: {}  (src<bak={}, src>=bak={})",
                        f.dst_storage_id, f.smaller_src_count, f.non_smaller_src_count
                    )))? {
                        return Ok(());
                    }
                }
                if sorted_folders.len() > 15
                    && !pager.line(ui::dim(&format!(
                        "  ... and {} more folder(s)",
                        sorted_folders.len() - 15
                    )))?
                {
                    return Ok(());
                }
            }
            let show_n = if limit == 0 {
                report.items.len()
            } else {
                limit.min(report.items.len())
            };
            if show_n > 0 {
                pager.line(format!(
                    "\n{}",
                    ui::section(&format!("Sample Conflicts ({show_n} of {}):", report.items.len()))
                ))?;
                for item in report.items.iter().take(show_n) {
                    let s_res = item.src_resolution.as_deref().unwrap_or("-");
                    let d_res = item.dst_resolution.as_deref().unwrap_or("-");
                    let marker = if let Some(diag) = &item.diagnosis {
                        diag.verdict.as_str()
                    } else if item.src_smaller_than_dst {
                        "src<bak"
                    } else {
                        "src>=bak"
                    };
                    let delta = item.src_byte_size - item.dst_byte_size;
                    let delta_note = if delta == 0 {
                        "same-bytes".to_string()
                    } else if delta > 0 {
                        format!("+{}", human_bytes(delta as u64))
                    } else {
                        format!("-{}", human_bytes(delta.unsigned_abs()))
                    };
                    let exif_tag = if item.src_missing_exif {
                        format!(" {}", ui::badge("src:EXIF欠損"))
                    } else {
                        String::new()
                    };
                    if !pager.line(format!(
                        "  - {} {}{}",
                        ui::badge(marker),
                        ui::path(&fmt_vault_path(&item.src_storage_id, &item.rel_path)),
                        exif_tag
                    ))? {
                        return Ok(());
                    }
                    if !pager.line(ui::dim(&format!(
                        "      src {} ({})  vs  {} {} ({})  [{} | copies {}v{}]",
                        human_bytes(item.src_byte_size.max(0) as u64),
                        s_res,
                        item.dst_storage_id,
                        human_bytes(item.dst_byte_size.max(0) as u64),
                        d_res,
                        delta_note,
                        item.src_copies,
                        item.dst_copies,
                    )))? {
                        return Ok(());
                    }
                    if let Some(diag) = &item.diagnosis {
                        let diff_s = diag
                            .first_diff_offset
                            .map(|o| format!("0x{o:X} ({o} B)"))
                            .unwrap_or_else(|| "-".to_string());
                        if !pager.line(format!(
                            "      diagnose: src={}  bak={}  first_diff={}",
                            ui::badge(diag.src_verdict.as_badge()),
                            ui::badge(diag.dst_verdict.as_badge()),
                            diff_s,
                        ))? {
                            return Ok(());
                        }
                        if !pager.line(ui::dim(&format!("      -> {}", diag.recommended_action)))? {
                            return Ok(());
                        }
                        for iss in &diag.src_issues {
                            if !pager.line(ui::err(&format!("        src! {iss}")))? {
                                return Ok(());
                            }
                        }
                        for iss in &diag.dst_issues {
                            if !pager.line(ui::err(&format!("        bak! {iss}")))? {
                                return Ok(());
                            }
                        }
                    }
                }
                if report.items.len() > show_n
                    && !pager.line(ui::dim(&format!(
                        "  ... and {} more (use `--limit 0` to show all)",
                        report.items.len() - show_n
                    )))?
                {
                    return Ok(());
                }
            }
            if let Some(first_pair) = report.by_pair.first() {
                pager.line(format!("\n{}", ui::section("Next steps (preview with `-n`):")))?;
                pager.line(ui::dim(&format!(
                    "  wingpv conflict {} --backup {} --diagnose",
                    first_pair.src_storage_id, first_pair.dst_storage_id
                )))?;
                pager.line(ui::dim(&format!(
                    "  wingpv conflict {} --backup {} --resolve use-backup -n",
                    first_pair.src_storage_id, first_pair.dst_storage_id
                )))?;
                pager.line(ui::dim(&format!(
                    "  wingpv conflict {} --backup {} --resolve trash --only-corrupt --allow-last-copy -n",
                    first_pair.src_storage_id, first_pair.dst_storage_id
                )))?;
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ConflictRemoveSrcItem {
    pub(crate) src_storage_id: String,
    pub(crate) dst_storage_id: String,
    pub(crate) rel_path: String,
    pub(crate) byte_size: u64,
    pub(crate) is_last_copy: bool,
    pub(crate) status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) record_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ConflictRemoveSrcReport {
    pub(crate) mode: String,
    pub(crate) dry_run: bool,
    pub(crate) matched: usize,
    pub(crate) succeeded: usize,
    pub(crate) would_apply: usize,
    pub(crate) last_copy_count: usize,
    pub(crate) skipped: usize,
    pub(crate) errors: usize,
    pub(crate) total_bytes: u64,
    pub(crate) items: Vec<ConflictRemoveSrcItem>,
}

/// Handle `wingpv conflict [TARGET] --resolve quarantine` and `--resolve trash`:
/// moves the conflicting `src` file into quarantine or `.wing-photovault-trash/` without touching `bak`.
pub(crate) fn cmd_conflict_remove_src(
    config_path: &Path,
    storage_filter: Option<&str>,
    path_filter: Option<&str>,
    args: &ConflictArgs,
    mode: ResolveConflictMode,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let mut db = if args.dry_run {
        Database::open_read_only(&cfg.general.db_path)?
    } else {
        let db = Database::open(&cfg.general.db_path)?;
        db.upsert_host(&cfg.host.id, &cfg.host.name, current_host_os())?;
        db
    };

    let managed_ids: Vec<&str> = match storage_filter {
        Some(s) => vec![s],
        None => managed_non_backup_storage_ids(&cfg),
    };
    let clean_prefix = path_filter.map(|p| p.replace('\\', "/").trim_end_matches('*').to_string());
    let sp = start_spinner(
        quiet || !matches!(format, OutputFormat::Text),
        "同パス内容衝突をカタログから検索中...",
    );
    let raw_pairs = match (storage_filter, args.backup.as_deref()) {
        (Some(src), Some(dst)) => {
            db.list_same_path_conflicts(src, dst, clean_prefix.as_deref())?
        }
        _ => {
            let all = db.list_all_managed_conflicts(&managed_ids, clean_prefix.as_deref())?;
            all.into_iter()
                .filter(|(_, d)| {
                    args.backup
                        .as_deref()
                        .map(|b| d.storage_id == b)
                        .unwrap_or(true)
                })
                .collect()
        }
    };
    sp.finish_and_clear();

    // Deduplicate by src.file_id (in case multiple backup storages conflict with the same src file)
    let mut seen_src: std::collections::HashSet<i64> = std::collections::HashSet::new();
    let mut pairs = Vec::new();
    for (s, d) in raw_pairs {
        if seen_src.insert(s.file_id) {
            if args.only_corrupt {
                let diag = diagnose_conflict_pair(&cfg, &s, &d);
                if diag.verdict != "SRC CORRUPT" {
                    continue;
                }
            }
            pairs.push((s, d));
        }
    }

    let storage_map: std::collections::HashMap<&str, &StorageConfig> =
        cfg.storages.iter().map(|s| (s.id.as_str(), s)).collect();

    let mut prepared = Vec::with_capacity(pairs.len());
    let mut last_copy_count = 0usize;
    let mut total_bytes = 0u64;
    for (s, d) in pairs {
        let is_last_copy = match s.content_id {
            Some(cid) => db.count_present_copies_for_content(cid, Some(s.file_id))? == 0,
            None => true,
        };
        if is_last_copy {
            last_copy_count += 1;
        }
        total_bytes = total_bytes.saturating_add(s.byte_size.max(0) as u64);
        prepared.push((s, d, is_last_copy));
    }

    let mode_label = match mode {
        ResolveConflictMode::Quarantine => "quarantine",
        ResolveConflictMode::Trash => "trash",
        _ => unreachable!(),
    };

    if !args.dry_run {
        if mode == ResolveConflictMode::Trash && last_copy_count > 0 && !args.allow_last_copy {
            anyhow::bail!(
                "refusing to trash {last_copy_count} conflicting source file(s) with no other copy of their content hash; preview with `-n` or pass `--allow-last-copy`"
            );
        }
        if !args.yes && !prepared.is_empty() && matches!(format, OutputFormat::Text) {
            let dest_desc = if mode == ResolveConflictMode::Trash {
                "ゴミ箱（.wing-photovault-trash）"
            } else {
                "隔離ボックス（quarantine）"
            };
            let warn = if last_copy_count > 0 {
                format!("（うち LAST COPY {last_copy_count} 件を含む）")
            } else {
                String::new()
            };
            if !ux::confirm_yes_no(&format!(
                "衝突している管理対象ファイル {} 件（{}）{}を{dest_desc}へ移動しますか？（バックアップ側は非破壊）",
                prepared.len(),
                human_bytes(total_bytes),
                warn
            ))? {
                println!("処理をキャンセルしました。");
                return Ok(());
            }
        }
    }

    let explicit_q_root: Option<PathBuf> = if let Some(dir) = args.quarantine_dir.as_ref() {
        Some(dir.clone())
    } else {
        cfg.storages
            .iter()
            .find(|s| s.tier == StorageTier::Quarantine && s.allows_mutation())
            .map(|qs| qs.root.clone())
    };
    let op_stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S_%3f").to_string();
    let op_group_id = format!("conflict-{mode_label}-{}", chrono::Utc::now().timestamp_millis());
    let expires_at = compute_trash_expires_at(cfg.trash.retention_days);

    let mut report = ConflictRemoveSrcReport {
        mode: mode_label.to_string(),
        dry_run: args.dry_run,
        matched: prepared.len(),
        succeeded: 0,
        would_apply: 0,
        last_copy_count,
        skipped: 0,
        errors: 0,
        total_bytes: 0,
        items: Vec::with_capacity(prepared.len()),
    };

    for (src, dst, is_last_copy) in prepared {
        let sz = src.byte_size.max(0) as u64;
        let Some(&st) = storage_map.get(src.storage_id.as_str()) else {
            report.errors += 1;
            report.items.push(ConflictRemoveSrcItem {
                src_storage_id: src.storage_id,
                dst_storage_id: dst.storage_id,
                rel_path: src.rel_path,
                byte_size: sz,
                is_last_copy,
                status: "error".into(),
                record_id: None,
                detail: Some("source storage not configured".into()),
            });
            continue;
        };
        if !st.allows_mutation() || st.tier == StorageTier::Backup || !st.root.is_dir() {
            report.skipped += 1;
            report.items.push(ConflictRemoveSrcItem {
                src_storage_id: src.storage_id,
                dst_storage_id: dst.storage_id,
                rel_path: src.rel_path,
                byte_size: sz,
                is_last_copy,
                status: "skipped_unsafe".into(),
                record_id: None,
                detail: Some("source storage is protected or offline (Fail Closed)".into()),
            });
            continue;
        }
        let src_abs = match safe_join_rel_path(&st.root, &src.rel_path, false) {
            Ok(p) => p,
            Err(err) => {
                report.errors += 1;
                report.items.push(ConflictRemoveSrcItem {
                    src_storage_id: src.storage_id,
                    dst_storage_id: dst.storage_id,
                    rel_path: src.rel_path,
                    byte_size: sz,
                    is_last_copy,
                    status: "error".into(),
                    record_id: None,
                    detail: Some(err),
                });
                continue;
            }
        };
        if !src_abs.is_file() {
            report.errors += 1;
            report.items.push(ConflictRemoveSrcItem {
                src_storage_id: src.storage_id,
                dst_storage_id: dst.storage_id,
                rel_path: src.rel_path,
                byte_size: sz,
                is_last_copy,
                status: "error".into(),
                record_id: None,
                detail: Some(format!("source file missing on disk: {}", src_abs.display())),
            });
            continue;
        }
        let Some(content_id) = src.content_id else {
            report.errors += 1;
            report.items.push(ConflictRemoveSrcItem {
                src_storage_id: src.storage_id,
                dst_storage_id: dst.storage_id,
                rel_path: src.rel_path,
                byte_size: sz,
                is_last_copy,
                status: "error".into(),
                record_id: None,
                detail: Some("missing content_id in catalog".into()),
            });
            continue;
        };
        let hash_algo_str = src
            .hash_algo
            .clone()
            .unwrap_or_else(|| "blake3".to_string());
        let hash_hex = src.hash_hex.clone().unwrap_or_default();
        let algo = parse_hash_algo_str(&hash_algo_str);

        let (box_root, box_rel) = match mode {
            ResolveConflictMode::Quarantine => match explicit_q_root.as_ref() {
                Some(qr) => (qr.clone(), format!("{op_stamp}/{}/{}", src.storage_id, src.rel_path)),
                None => (
                    st.root.join(QUARANTINE_DIR_NAME),
                    format!("{op_stamp}/{}", src.rel_path),
                ),
            },
            ResolveConflictMode::Trash => (
                st.root.join(TRASH_DIR_NAME),
                format!("{op_stamp}/{}", src.rel_path),
            ),
            _ => unreachable!(),
        };
        let box_abs = match safe_join_rel_path(&box_root, &box_rel, false) {
            Ok(p) => p,
            Err(err) => {
                report.errors += 1;
                report.items.push(ConflictRemoveSrcItem {
                    src_storage_id: src.storage_id,
                    dst_storage_id: dst.storage_id,
                    rel_path: src.rel_path,
                    byte_size: sz,
                    is_last_copy,
                    status: "error".into(),
                    record_id: None,
                    detail: Some(err),
                });
                continue;
            }
        };
        let box_abs_str = box_abs.to_string_lossy().into_owned();

        if args.dry_run {
            report.would_apply += 1;
            report.total_bytes += sz;
            report.items.push(ConflictRemoveSrcItem {
                src_storage_id: src.storage_id,
                dst_storage_id: dst.storage_id,
                rel_path: src.rel_path,
                byte_size: sz,
                is_last_copy,
                status: format!("would_{mode_label}"),
                record_id: None,
                detail: Some(box_abs_str),
            });
            continue;
        }

        let jid = db.insert_journal_entry(&JournalEntryInput {
            op_group_id: op_group_id.clone(),
            op_type: format!("conflict_{mode_label}"),
            state: "planned".to_string(),
            host_id: Some(cfg.host.id.clone()),
            asset_id: src.asset_id,
            file_id: Some(src.file_id),
            src_storage_id: Some(src.storage_id.clone()),
            src_rel_path: Some(src.rel_path.clone()),
            dst_storage_id: Some(src.storage_id.clone()),
            dst_rel_path: Some(box_abs_str.clone()),
            expected_algo: Some(hash_algo_str.clone()),
            expected_hash: (!hash_hex.is_empty()).then_some(hash_hex.clone()),
            actual_hash: None,
            byte_size: Some(src.byte_size),
            error_message: is_last_copy.then(|| "last_copy_confirmed".to_string()),
        })?;

        match move_file_to_hidden_box(&src_abs, &box_abs, algo, &hash_hex, false) {
            Ok(()) => {
                let rec_id = match mode {
                    ResolveConflictMode::Quarantine => {
                        let qid = db.commit_quarantine_record(&QuarantineRecordInput {
                            file_id: src.file_id,
                            asset_id: src.asset_id,
                            content_id,
                            orig_storage_id: src.storage_id.clone(),
                            orig_rel_path: src.rel_path.clone(),
                            orig_role: src.role.clone(),
                            quarantine_path: box_abs_str,
                            hash_algo: hash_algo_str,
                            hash_hex,
                            byte_size: src.byte_size,
                            reason: format!("conflict:{}", dst.storage_id),
                        })?;
                        db.update_journal_state(jid, "committed", None, None)?;
                        qid
                    }
                    ResolveConflictMode::Trash => db.commit_trash_record(
                        &TrashRecordInput {
                            file_id: src.file_id,
                            asset_id: src.asset_id,
                            content_id,
                            orig_storage_id: src.storage_id.clone(),
                            orig_rel_path: src.rel_path.clone(),
                            orig_role: src.role.clone(),
                            trash_path: box_abs_str,
                            hash_algo: hash_algo_str,
                            hash_hex,
                            byte_size: src.byte_size,
                            reason: format!("conflict:{}", dst.storage_id),
                            is_last_copy,
                            expires_at: expires_at.clone(),
                        },
                        Some(jid),
                    )?,
                    _ => unreachable!(),
                };
                report.succeeded += 1;
                report.total_bytes += sz;
                report.items.push(ConflictRemoveSrcItem {
                    src_storage_id: src.storage_id,
                    dst_storage_id: dst.storage_id,
                    rel_path: src.rel_path,
                    byte_size: sz,
                    is_last_copy,
                    status: format!("{mode_label}d"),
                    record_id: Some(rec_id),
                    detail: None,
                });
            }
            Err(err) => {
                let msg = format!("{err}");
                let _ = db.update_journal_state(jid, "failed", None, Some(&msg));
                report.errors += 1;
                report.items.push(ConflictRemoveSrcItem {
                    src_storage_id: src.storage_id,
                    dst_storage_id: dst.storage_id,
                    rel_path: src.rel_path,
                    byte_size: sz,
                    is_last_copy,
                    status: "error".into(),
                    record_id: None,
                    detail: Some(msg),
                });
            }
        }
    }

    if report.succeeded > 0 {
        refresh_summaries_with_spinner(&db, quiet);
    }

    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        OutputFormat::Jsonl => {
            for item in &report.items {
                println!("{}", serde_json::to_string(item)?);
            }
        }
        OutputFormat::Text => {
            let prefix = if report.dry_run { "[dry-run] " } else { "" };
            println!(
                "{prefix}Conflict Resolve ({}): matched={} succeeded={} would_apply={} bytes={} last_copy={} skipped={} errors={}",
                report.mode,
                report.matched,
                report.succeeded,
                report.would_apply,
                human_bytes(report.total_bytes),
                report.last_copy_count,
                report.skipped,
                report.errors
            );
            for item in &report.items {
                let rid = item
                    .record_id
                    .map(|id| format!(" #{id}"))
                    .unwrap_or_default();
                let warn = if item.is_last_copy { " [LAST COPY!]" } else { "" };
                let detail = item
                    .detail
                    .as_deref()
                    .map(|d| format!(" — {d}"))
                    .unwrap_or_default();
                println!(
                    "  - [{:<17}]{} {} ({}){}{}",
                    item.status,
                    rid,
                    fmt_vault_path(&item.src_storage_id, &item.rel_path),
                    human_bytes(item.byte_size),
                    warn,
                    detail
                );
            }
        }
    }

    Ok(())
}

pub(crate) fn cmd_resolve_conflict(
    config_path: &Path,
    args: &ResolveConflictArgs,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let path_is_wildcard = args
        .path
        .as_deref()
        .map(|p| {
            let norm = p.replace('\\', "/");
            norm.ends_with('*') || norm.ends_with('/')
        })
        .unwrap_or(false);
    if args.all || args.path_prefix.is_some() || path_is_wildcard {
        return cmd_resolve_conflict_batch(config_path, args, quiet, format);
    }

    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let mut db = if args.dry_run {
        Database::open_read_only(&cfg.general.db_path)?
    } else {
        Database::open(&cfg.general.db_path)?
    };

    // 1. Resolve target (src_storage, src_rel_path, dst_storage, dst_rel_path, failed_journal_id)
    let (src_storage_id, src_rel_path, dst_storage_id, dst_rel_path, failed_journal_id) =
        if let Some(jid) = args.journal_id {
            let row = db
                .get_journal_entry(jid)?
                .with_context(|| format!("journal entry #{jid} not found"))?;
            let src_st = args
                .storage
                .clone()
                .or(row.src_storage_id.clone())
                .with_context(|| format!("journal entry #{jid} has no src_storage_id"))?;
            let src_rel = args
                .path
                .clone()
                .or(row.src_rel_path.clone())
                .with_context(|| format!("journal entry #{jid} has no src_rel_path"))?;
            let dst_st = args.from.clone().or(row.dst_storage_id.clone());
            let dst_rel = row.dst_rel_path.clone().or_else(|| Some(src_rel.clone()));
            (src_st, src_rel, dst_st, dst_rel, Some(jid))
        } else {
            let src_st = args
                .storage
                .clone()
                .context("either --journal-id or <storage:path> target must be provided")?;
            let src_rel = args
                .path
                .clone()
                .context("either --journal-id or <storage:path> target must be provided")?;
            let dst_st = args.from.clone();
            let dst_rel = Some(src_rel.clone());
            (src_st, src_rel, dst_st, dst_rel, None)
        };

    // 2. Fail Closed: validate managed source storage (NEVER mutate read_only / external / backup)
    let src_storage = cfg
        .storages
        .iter()
        .find(|s| s.id == src_storage_id)
        .with_context(|| format!("source storage '{}' not found in config", src_storage_id))?;
    if !src_storage.allows_mutation()
        || src_storage.tier == StorageTier::Backup
        || src_storage.backup_mode != BackupMode::None
    {
        anyhow::bail!(
            "refusing to modify protected/backup storage '{}' (access_mode={:?}, tier={:?}, backup_mode={:?}); Fail Closed",
            src_storage.id,
            src_storage.access_mode,
            src_storage.tier,
            src_storage.backup_mode
        );
    }
    if !src_storage.root.is_dir() {
        anyhow::bail!(
            "source storage '{}' is offline: {}",
            src_storage.id,
            src_storage.root.display()
        );
    }
    match verify_volume_identity(&src_storage.root, src_storage.volume_id.as_deref()) {
        VolumeCheck::Matched(_) | VolumeCheck::Unconstrained { .. } => {}
        VolumeCheck::MissingMarker { expected } => {
            anyhow::bail!(
                "source storage '{}' missing volume_id marker (expected={}); Fail Closed",
                src_storage.id,
                expected
            );
        }
        VolumeCheck::Mismatch { expected, found } => {
            anyhow::bail!(
                "source storage '{}' volume_id mismatch (expected={}, found={}); Fail Closed",
                src_storage.id,
                expected,
                found
            );
        }
    }

    let src_detail = db
        .get_file_conflict_detail(&src_storage_id, &src_rel_path)?
        .with_context(|| {
            format!("source file '{src_storage_id}:{src_rel_path}' not found in catalog")
        })?;
    if src_detail.presence != "present" {
        anyhow::bail!(
            "source file '{src_storage_id}:{src_rel_path}' is not present in catalog (presence={})",
            src_detail.presence
        );
    }
    let src_abs = safe_join_rel_path(&src_storage.root, &src_rel_path, false)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    if !src_abs.is_file() {
        anyhow::bail!("source file missing on disk: {}", src_abs.display());
    }

    let src_res = format_resolution(src_detail.width, src_detail.height);

    match args.mode {
        ResolveConflictMode::UseBackup => {
            let dst_st_id = match dst_storage_id {
                Some(id) => id,
                None => {
                    let mut candidates: Vec<String> = Vec::new();
                    for s in &cfg.storages {
                        if s.id == src_storage_id
                            || (s.tier != StorageTier::Backup && s.backup_mode == BackupMode::None)
                        {
                            continue;
                        }
                        if let Some(d) = db.get_file_conflict_detail(&s.id, &src_rel_path)? {
                            if d.presence == "present"
                                && d.content_id.is_some()
                                && d.content_id != src_detail.content_id
                            {
                                candidates.push(s.id.clone());
                            }
                        }
                    }
                    candidates.sort();
                    candidates.dedup();
                    match candidates.len() {
                        1 => candidates.remove(0),
                        0 => anyhow::bail!(
                            "--resolve use-backup requires --backup <backup_storage_id> (no conflicting backup copy found for '{src_storage_id}:{src_rel_path}')"
                        ),
                        _ => anyhow::bail!(
                            "multiple conflicting backup storages found for '{src_storage_id}:{src_rel_path}': {}; specify `--backup <backup_storage_id>`",
                            candidates.join(", ")
                        ),
                    }
                }
            };
            if dst_st_id == src_storage_id {
                anyhow::bail!(
                    "--backup storage '{}' must differ from source storage '{}' (Fail Closed)",
                    dst_st_id,
                    src_storage_id
                );
            }
            let dst_rel = dst_rel_path.unwrap_or_else(|| src_rel_path.clone());
            let dst_storage = cfg
                .storages
                .iter()
                .find(|s| s.id == dst_st_id)
                .with_context(|| format!("backup storage '{}' not found in config", dst_st_id))?;
            if !dst_storage.root.is_dir() {
                anyhow::bail!(
                    "backup storage '{}' is offline: {}",
                    dst_storage.id,
                    dst_storage.root.display()
                );
            }
            match verify_volume_identity(&dst_storage.root, dst_storage.volume_id.as_deref()) {
                VolumeCheck::Matched(_) | VolumeCheck::Unconstrained { .. } => {}
                VolumeCheck::MissingMarker { expected } => {
                    anyhow::bail!(
                        "backup storage '{}' missing volume_id marker (expected={}); Fail Closed",
                        dst_storage.id,
                        expected
                    );
                }
                VolumeCheck::Mismatch { expected, found } => {
                    anyhow::bail!(
                        "backup storage '{}' volume_id mismatch (expected={}, found={}); Fail Closed",
                        dst_storage.id,
                        expected,
                        found
                    );
                }
            }
            let dst_detail = db
                .get_file_conflict_detail(&dst_st_id, &dst_rel)?
                .with_context(|| {
                    format!("backup file '{dst_st_id}:{dst_rel}' not found in catalog")
                })?;
            if dst_detail.presence != "present" {
                anyhow::bail!(
                    "backup file '{dst_st_id}:{dst_rel}' is not present in catalog (presence={})",
                    dst_detail.presence
                );
            }
            if src_detail.content_id.is_some() && src_detail.content_id == dst_detail.content_id {
                anyhow::bail!(
                    "source '{src_storage_id}:{src_rel_path}' and backup '{dst_st_id}:{dst_rel}' already have identical content; nothing to resolve"
                );
            }
            let dst_abs = safe_join_rel_path(&dst_storage.root, &dst_rel, false)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if !dst_abs.is_file() {
                anyhow::bail!("backup file missing on disk: {}", dst_abs.display());
            }

            let quarantine_root: Option<PathBuf> = if let Some(dir) = args.quarantine_to.as_ref() {
                Some(dir.clone())
            } else if let Some(qs) = cfg
                .storages
                .iter()
                .find(|s| s.tier == StorageTier::Quarantine && s.allows_mutation())
            {
                Some(qs.root.clone())
            } else {
                Some(src_storage.root.join(QUARANTINE_DIR_NAME))
            };
            let op_group_id = format!("resolve-conflict-{}", chrono::Utc::now().timestamp_millis());
            let q_rel = format!("{op_group_id}/{src_storage_id}/{src_rel_path}");
            let quarantine_abs: Option<PathBuf> = match quarantine_root.as_ref() {
                Some(qr) => Some(
                    safe_join_rel_path(qr, &q_rel, false)
                        .map_err(|e| anyhow::anyhow!("{e}"))?,
                ),
                None => None,
            };
            let dst_res = format_resolution(dst_detail.width, dst_detail.height);

            if args.dry_run {
                let report = ResolveConflictReport {
                    dry_run: true,
                    mode: ResolveConflictMode::UseBackup,
                    src_storage_id: src_storage_id.clone(),
                    src_rel_path: src_rel_path.clone(),
                    src_byte_size: src_detail.byte_size,
                    src_resolution: src_res.clone(),
                    dst_storage_id: Some(dst_st_id.clone()),
                    dst_rel_path: Some(dst_rel.clone()),
                    dst_byte_size: Some(dst_detail.byte_size),
                    dst_resolution: dst_res.clone(),
                    quarantine_path: quarantine_abs
                        .as_ref()
                        .map(|p| p.to_string_lossy().into_owned()),
                    quarantine_record_id: None,
                    renamed_rel_path: None,
                    resolved_journal_id: failed_journal_id,
                };
                print_resolve_conflict_report(&report, format)?;
                return Ok(());
            }
            let quarantine_abs = quarantine_abs.context("quarantine destination missing")?;

            if !args.yes && matches!(format, OutputFormat::Text) {
                println!("=== Resolve Conflict (use-backup) ===");
                println!(
                    "  コピー元 (バックアップ): {} ({}, {})",
                    fmt_vault_path(&dst_st_id, &dst_rel),
                    human_bytes(dst_detail.byte_size.max(0) as u64),
                    dst_res.as_deref().unwrap_or("-")
                );
                println!(
                    "  置換対象 (上書き先)    : {} ({}, {})",
                    fmt_vault_path(&src_storage_id, &src_rel_path),
                    human_bytes(src_detail.byte_size.max(0) as u64),
                    src_res.as_deref().unwrap_or("-")
                );
                println!("  旧ファイル退避先       : {}", quarantine_abs.display());
                print!("\n旧ファイルを隔離退避し、バックアップ原本で差し替えますか？ [y/N]: ");
                io::stdout().flush()?;
                let mut line = String::new();
                io::stdin().read_line(&mut line)?;
                let ans = line.trim().to_ascii_lowercase();
                if ans != "y" && ans != "yes" {
                    println!("キャンセルしました。変更は行っていません。");
                    return Ok(());
                }
            }

            let src_algo = hash_algo_from_str(src_detail.hash_algo.as_deref(), cfg.hash.algorithm);
            let dst_algo = hash_algo_from_str(dst_detail.hash_algo.as_deref(), cfg.hash.algorithm);

            let sp = start_spinner(quiet, "元ファイルとバックアップ原本のハッシュを検証中...");
            let src_disk_hash = hash_file(&src_abs, src_algo, false)?.hash_hex;
            if let Some(ref expected) = src_detail.hash_hex {
                if !expected.eq_ignore_ascii_case(&src_disk_hash) {
                    sp.finish_and_clear();
                    anyhow::bail!(
                        "source file hash mismatch on disk vs catalog ({} != {}); run `wingpv scan {}` first (Fail Closed)",
                        src_disk_hash,
                        expected,
                        src_storage_id
                    );
                }
            }
            let dst_disk_hash = hash_file(&dst_abs, dst_algo, false)?.hash_hex;
            if let Some(ref expected) = dst_detail.hash_hex {
                if !expected.eq_ignore_ascii_case(&dst_disk_hash) {
                    sp.finish_and_clear();
                    anyhow::bail!(
                        "backup file hash mismatch on disk vs catalog ({} != {}); refusing replacement (Fail Closed)",
                        dst_disk_hash,
                        expected
                    );
                }
            }

            let journal_id = db.insert_journal_entry(&JournalEntryInput {
                op_group_id: op_group_id.clone(),
                op_type: "resolve_conflict".to_string(),
                state: "planned".to_string(),
                host_id: Some(cfg.host.id.clone()),
                asset_id: dst_detail.asset_id,
                file_id: Some(src_detail.file_id),
                src_storage_id: Some(dst_st_id.clone()),
                src_rel_path: Some(dst_rel.clone()),
                dst_storage_id: Some(src_storage_id.clone()),
                dst_rel_path: Some(src_rel_path.clone()),
                expected_algo: Some(dst_algo.as_str().to_string()),
                expected_hash: Some(dst_disk_hash.clone()),
                actual_hash: None,
                byte_size: Some(dst_detail.byte_size),
                error_message: None,
            })?;

            // Step A: Hash-verified copy of old src -> quarantine
            sp.set_message("元ファイルを隔離フォルダへコピー＆ハッシュ検証中...");
            let q_copy = verified_copy_file(
                &src_abs,
                &quarantine_abs,
                src_algo,
                Some(&src_disk_hash),
                false,
            );
            if !matches!(q_copy.status, CopyStatus::Copied | CopyStatus::SkippedIdentical) {
                sp.finish_and_clear();
                let msg = format!(
                    "quarantine copy failed (status={:?}): {}",
                    q_copy.status,
                    q_copy.detail.as_deref().unwrap_or("")
                );
                let _ = db.update_journal_state(
                    journal_id,
                    "failed",
                    q_copy.hash_hex.as_deref(),
                    Some(&msg),
                );
                anyhow::bail!("{msg}");
            }

            // Step B: Remove old src ONLY after quarantine copy is verified on disk
            std::fs::remove_file(&src_abs).with_context(|| {
                format!(
                    "failed to remove old source file after quarantine (safe copy at {})",
                    quarantine_abs.display()
                )
            })?;

            // Step C: Hash-verified copy of backup original -> src
            sp.set_message("バックアップ原本を元パスへコピー＆ハッシュ検証中...");
            let restore_copy = verified_copy_file(
                &dst_abs,
                &src_abs,
                dst_algo,
                Some(&dst_disk_hash),
                false,
            );
            if restore_copy.status != CopyStatus::Copied {
                sp.finish_and_clear();
                let _ = verified_copy_file(
                    &quarantine_abs,
                    &src_abs,
                    src_algo,
                    Some(&src_disk_hash),
                    false,
                );
                let msg = format!(
                    "backup copy verification failed (status={:?}): {}",
                    restore_copy.status,
                    restore_copy.detail.as_deref().unwrap_or("")
                );
                let _ = db.update_journal_state(
                    journal_id,
                    "failed",
                    restore_copy.hash_hex.as_deref(),
                    Some(&msg),
                );
                anyhow::bail!(
                    "{msg}; old source preserved in quarantine: {}",
                    quarantine_abs.display()
                );
            }

            let new_meta = std::fs::metadata(&src_abs)?;
            let new_byte_size = new_meta.len() as i64;
            let new_mtime_ns = new_meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos() as i64)
                .unwrap_or(dst_detail.mtime_ns);
            let src_content_id = src_detail
                .content_id
                .context("source file has no content_id in catalog")?;

            sp.set_message("カタログ DB とジャーナルを更新中...");
            let qrec_id = db.commit_conflict_replace_from_backup(
                &QuarantineRecordInput {
                    file_id: src_detail.file_id,
                    asset_id: src_detail.asset_id,
                    content_id: src_content_id,
                    orig_storage_id: src_storage_id.clone(),
                    orig_rel_path: src_rel_path.clone(),
                    orig_role: src_detail.role.clone(),
                    quarantine_path: quarantine_abs.to_string_lossy().into_owned(),
                    hash_algo: src_algo.as_str().to_string(),
                    hash_hex: src_disk_hash,
                    byte_size: src_detail.byte_size,
                    reason: format!(
                        "resolve-conflict: replaced from {}",
                        fmt_vault_path(&dst_st_id, &dst_rel)
                    ),
                },
                src_detail.file_id,
                dst_detail.content_id,
                dst_detail.asset_id,
                new_byte_size,
                new_mtime_ns,
                journal_id,
                restore_copy.hash_hex.as_deref().unwrap_or(&dst_disk_hash),
                failed_journal_id,
            )?;
            sp.finish_and_clear();
            refresh_summaries_with_spinner(&db, quiet);

            let report = ResolveConflictReport {
                dry_run: false,
                mode: ResolveConflictMode::UseBackup,
                src_storage_id,
                src_rel_path,
                src_byte_size: src_detail.byte_size,
                src_resolution: src_res,
                dst_storage_id: Some(dst_st_id),
                dst_rel_path: Some(dst_rel),
                dst_byte_size: Some(dst_detail.byte_size),
                dst_resolution: dst_res,
                quarantine_path: Some(quarantine_abs.to_string_lossy().into_owned()),
                quarantine_record_id: Some(qrec_id),
                renamed_rel_path: None,
                resolved_journal_id: failed_journal_id,
            };
            print_resolve_conflict_report(&report, format)?;
        }
        ResolveConflictMode::Rename => {
            let (new_rel_path, new_file_name, new_file_stem) =
                build_renamed_rel_path(&src_rel_path, &args.suffix)?;
            let new_abs = safe_join_rel_path(&src_storage.root, &new_rel_path, false)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if new_abs.exists() {
                anyhow::bail!(
                    "refusing to rename: destination already exists on disk: {} (Safety Invariant #2)",
                    new_abs.display()
                );
            }
            if db.get_file_conflict_detail(&src_storage_id, &new_rel_path)?.is_some() {
                anyhow::bail!(
                    "refusing to rename: destination already exists in catalog: {}:{}",
                    src_storage_id,
                    new_rel_path
                );
            }

            if args.dry_run {
                let report = ResolveConflictReport {
                    dry_run: true,
                    mode: ResolveConflictMode::Rename,
                    src_storage_id,
                    src_rel_path,
                    src_byte_size: src_detail.byte_size,
                    src_resolution: src_res,
                    dst_storage_id,
                    dst_rel_path,
                    dst_byte_size: None,
                    dst_resolution: None,
                    quarantine_path: None,
                    quarantine_record_id: None,
                    renamed_rel_path: Some(new_rel_path),
                    resolved_journal_id: failed_journal_id,
                };
                print_resolve_conflict_report(&report, format)?;
                return Ok(());
            }

            if !args.yes && matches!(format, OutputFormat::Text) {
                println!("=== Resolve Conflict (rename) ===");
                println!("  リネーム元: {}", fmt_vault_path(&src_storage_id, &src_rel_path));
                println!("  リネーム先: {}", fmt_vault_path(&src_storage_id, &new_rel_path));
                print!("\n元ファイルをリネームして DB を更新しますか？ [y/N]: ");
                io::stdout().flush()?;
                let mut line = String::new();
                io::stdin().read_line(&mut line)?;
                let ans = line.trim().to_ascii_lowercase();
                if ans != "y" && ans != "yes" {
                    println!("キャンセルしました。変更は行っていません。");
                    return Ok(());
                }
            }

            let op_group_id = format!("resolve-conflict-{}", chrono::Utc::now().timestamp_millis());
            let journal_id = db.insert_journal_entry(&JournalEntryInput {
                op_group_id,
                op_type: "resolve_conflict".to_string(),
                state: "planned".to_string(),
                host_id: Some(cfg.host.id.clone()),
                asset_id: src_detail.asset_id,
                file_id: Some(src_detail.file_id),
                src_storage_id: Some(src_storage_id.clone()),
                src_rel_path: Some(src_rel_path.clone()),
                dst_storage_id: Some(src_storage_id.clone()),
                dst_rel_path: Some(new_rel_path.clone()),
                expected_algo: src_detail.hash_algo.clone(),
                expected_hash: src_detail.hash_hex.clone(),
                actual_hash: src_detail.hash_hex.clone(),
                byte_size: Some(src_detail.byte_size),
                error_message: None,
            })?;

            if new_abs.exists() {
                let _ = db.update_journal_state(
                    journal_id,
                    "failed",
                    None,
                    Some("destination appeared before rename"),
                );
                anyhow::bail!("destination appeared before rename: {}", new_abs.display());
            }
            std::fs::rename(&src_abs, &new_abs).with_context(|| {
                format!(
                    "failed to rename {} -> {}",
                    src_abs.display(),
                    new_abs.display()
                )
            })?;

            db.commit_conflict_rename_src(
                src_detail.file_id,
                &src_storage_id,
                &new_rel_path,
                &new_file_name,
                &new_file_stem,
                journal_id,
                failed_journal_id,
            )?;
            refresh_summaries_with_spinner(&db, quiet);

            let report = ResolveConflictReport {
                dry_run: false,
                mode: ResolveConflictMode::Rename,
                src_storage_id,
                src_rel_path,
                src_byte_size: src_detail.byte_size,
                src_resolution: src_res,
                dst_storage_id,
                dst_rel_path,
                dst_byte_size: None,
                dst_resolution: None,
                quarantine_path: None,
                quarantine_record_id: None,
                renamed_rel_path: Some(new_rel_path),
                resolved_journal_id: failed_journal_id,
            };
            print_resolve_conflict_report(&report, format)?;
        }
        ResolveConflictMode::Quarantine | ResolveConflictMode::Trash => {
            unreachable!("handled by cmd_conflict_remove_src");
        }
    }

    Ok(())
}

pub(crate) fn print_resolve_conflict_report(
    report: &ResolveConflictReport,
    format: OutputFormat,
) -> Result<()> {
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(report)?),
        OutputFormat::Jsonl => println!("{}", serde_json::to_string(report)?),
        OutputFormat::Text => {
            let prefix = if report.dry_run { "[dry-run] " } else { "" };
            match report.mode {
                ResolveConflictMode::UseBackup => {
                    println!("{prefix}Resolve conflict (use-backup):");
                    if let (Some(dst_st), Some(dst_rel)) =
                        (&report.dst_storage_id, &report.dst_rel_path)
                    {
                        println!(
                            "  from (backup)  : {} ({}, {})",
                            fmt_vault_path(dst_st, dst_rel),
                            human_bytes(report.dst_byte_size.unwrap_or(0).max(0) as u64),
                            report.dst_resolution.as_deref().unwrap_or("-")
                        );
                    }
                    println!(
                        "  to   (replace) : {} ({}, {})",
                        fmt_vault_path(&report.src_storage_id, &report.src_rel_path),
                        human_bytes(report.src_byte_size.max(0) as u64),
                        report.src_resolution.as_deref().unwrap_or("-")
                    );
                    if let Some(ref qp) = report.quarantine_path {
                        if let Some(qid) = report.quarantine_record_id {
                            println!("  quarantined old: #{qid} -> {qp}");
                        } else {
                            println!("  quarantine plan: {qp}");
                        }
                    }
                    if let Some(jid) = report.resolved_journal_id {
                        if report.dry_run {
                            println!("  journal to resolve : #{jid}");
                        } else {
                            println!("  journal resolved   : #{jid}");
                        }
                    }
                }
                ResolveConflictMode::Rename => {
                    println!("{prefix}Resolve conflict (rename):");
                    println!("  from: {}", fmt_vault_path(&report.src_storage_id, &report.src_rel_path));
                    if let Some(ref new_rel) = report.renamed_rel_path {
                        println!("  to  : {}", fmt_vault_path(&report.src_storage_id, new_rel));
                    }
                    if let Some(jid) = report.resolved_journal_id {
                        if report.dry_run {
                            println!("  journal to resolve : #{jid}");
                        } else {
                            println!("  journal resolved   : #{jid}");
                        }
                    }
                }
                ResolveConflictMode::Quarantine | ResolveConflictMode::Trash => {
                    unreachable!("handled by cmd_conflict_remove_src");
                }
            }
            if report.dry_run {
                if report.mode == ResolveConflictMode::UseBackup && report.quarantine_path.is_none()
                {
                    println!(
                        "\nRun without `--dry-run` and pass `--quarantine-dir <DIR>` (or configure a `tier = \"quarantine\"` storage) to apply."
                    );
                } else {
                    println!("\nRun without `--dry-run` to apply.");
                }
            }
        }
    }
    Ok(())
}

#[derive(Debug, Serialize)]
pub(crate) struct ResolveConflictBatchItem {
    pub(crate) rel_path: String,
    pub(crate) src_byte_size: i64,
    pub(crate) dst_byte_size: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) src_resolution: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) dst_resolution: Option<String>,
    pub(crate) status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) detail: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct ResolveConflictBatchReport {
    pub(crate) dry_run: bool,
    pub(crate) mode: ResolveConflictMode,
    pub(crate) src_storage_id: String,
    pub(crate) dst_storage_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) path_prefix: Option<String>,
    pub(crate) total_conflicts: usize,
    pub(crate) eligible: usize,
    pub(crate) resolved: usize,
    pub(crate) skipped_src_not_smaller: usize,
    pub(crate) failed: usize,
    pub(crate) quarantine_bytes: u64,
    pub(crate) restore_bytes: u64,
    pub(crate) items: Vec<ResolveConflictBatchItem>,
}

pub(crate) fn cmd_resolve_conflict_batch(
    config_path: &Path,
    args: &ResolveConflictArgs,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }
    let src_storage_id = args
        .storage
        .clone()
        .context("batch conflict resolution requires `<storage>` target")?;
    let dst_storage_id = args
        .from
        .clone()
        .context("batch conflict resolution requires `--backup <backup_storage_id>`")?;
    if dst_storage_id == src_storage_id {
        anyhow::bail!(
            "--backup storage '{}' must differ from source storage '{}' (Fail Closed)",
            dst_storage_id,
            src_storage_id
        );
    }

    let effective_prefix: Option<String> = if args.all {
        args.path_prefix.clone()
    } else if let Some(ref p) = args.path_prefix {
        Some(p.clone())
    } else {
        args.path.as_deref().map(|p| {
            p.replace('\\', "/").trim_end_matches('*').to_string()
        })
    };

    let src_storage = cfg
        .storages
        .iter()
        .find(|s| s.id == src_storage_id)
        .with_context(|| format!("source storage '{}' not found in config", src_storage_id))?;
    if !src_storage.allows_mutation()
        || src_storage.tier == StorageTier::Backup
        || src_storage.backup_mode != BackupMode::None
    {
        anyhow::bail!(
            "refusing to modify protected/backup storage '{}' (access_mode={:?}, tier={:?}, backup_mode={:?}); Fail Closed",
            src_storage.id,
            src_storage.access_mode,
            src_storage.tier,
            src_storage.backup_mode
        );
    }
    if !src_storage.root.is_dir() {
        anyhow::bail!(
            "source storage '{}' is offline: {}",
            src_storage.id,
            src_storage.root.display()
        );
    }
    match verify_volume_identity(&src_storage.root, src_storage.volume_id.as_deref()) {
        VolumeCheck::Matched(_) | VolumeCheck::Unconstrained { .. } => {}
        VolumeCheck::MissingMarker { expected } => {
            anyhow::bail!(
                "source storage '{}' missing volume_id marker (expected={}); Fail Closed",
                src_storage.id,
                expected
            );
        }
        VolumeCheck::Mismatch { expected, found } => {
            anyhow::bail!(
                "source storage '{}' volume_id mismatch (expected={}, found={}); Fail Closed",
                src_storage.id,
                expected,
                found
            );
        }
    }

    let dst_storage = cfg
        .storages
        .iter()
        .find(|s| s.id == dst_storage_id)
        .with_context(|| format!("backup storage '{}' not found in config", dst_storage_id))?;
    if !dst_storage.root.is_dir() {
        anyhow::bail!(
            "backup storage '{}' is offline: {}",
            dst_storage.id,
            dst_storage.root.display()
        );
    }
    match verify_volume_identity(&dst_storage.root, dst_storage.volume_id.as_deref()) {
        VolumeCheck::Matched(_) | VolumeCheck::Unconstrained { .. } => {}
        VolumeCheck::MissingMarker { expected } => {
            anyhow::bail!(
                "backup storage '{}' missing volume_id marker (expected={}); Fail Closed",
                dst_storage.id,
                expected
            );
        }
        VolumeCheck::Mismatch { expected, found } => {
            anyhow::bail!(
                "backup storage '{}' volume_id mismatch (expected={}, found={}); Fail Closed",
                dst_storage.id,
                expected,
                found
            );
        }
    }

    let quarantine_root: Option<PathBuf> = match args.mode {
        ResolveConflictMode::UseBackup => {
            if let Some(dir) = args.quarantine_to.as_ref() {
                Some(dir.clone())
            } else if let Some(qs) = cfg
                .storages
                .iter()
                .find(|s| s.tier == StorageTier::Quarantine && s.allows_mutation())
            {
                Some(qs.root.clone())
            } else {
                Some(src_storage.root.join(QUARANTINE_DIR_NAME))
            }
        }
        ResolveConflictMode::Rename => None,
        ResolveConflictMode::Quarantine | ResolveConflictMode::Trash => {
            unreachable!("handled by cmd_conflict_remove_src");
        }
    };

    let mut db = if args.dry_run {
        Database::open_read_only(&cfg.general.db_path)?
    } else {
        Database::open(&cfg.general.db_path)?
    };

    let sp = start_spinner(quiet, "同パス内容衝突をカタログから検索中...");
    let pairs = db.list_same_path_conflicts(
        &src_storage_id,
        &dst_storage_id,
        effective_prefix.as_deref(),
    )?;
    sp.finish_and_clear();

    let total_conflicts = pairs.len();
    let mut eligible_pairs = Vec::new();
    let mut skipped_items = Vec::new();

    for (src, dst) in pairs {
        if args.mode == ResolveConflictMode::UseBackup
            && !args.allow_larger_src
            && src.byte_size >= dst.byte_size
        {
            skipped_items.push(ResolveConflictBatchItem {
                rel_path: src.rel_path,
                src_byte_size: src.byte_size,
                dst_byte_size: dst.byte_size,
                src_resolution: format_resolution(src.width, src.height),
                dst_resolution: format_resolution(dst.width, dst.height),
                status: "skipped_src_not_smaller".to_string(),
                detail: Some("src >= dst (pass --allow-larger-src to include)".to_string()),
            });
            continue;
        }
        eligible_pairs.push((src, dst));
    }

    let quarantine_bytes: u64 = if args.mode == ResolveConflictMode::UseBackup {
        eligible_pairs
            .iter()
            .map(|(s, _)| s.byte_size.max(0) as u64)
            .sum()
    } else {
        0
    };
    let restore_bytes: u64 = if args.mode == ResolveConflictMode::UseBackup {
        eligible_pairs
            .iter()
            .map(|(_, d)| d.byte_size.max(0) as u64)
            .sum()
    } else {
        0
    };

    if args.dry_run || eligible_pairs.is_empty() {
        let mut items: Vec<ResolveConflictBatchItem> = eligible_pairs
            .iter()
            .map(|(s, d)| {
                let detail = match args.mode {
                    ResolveConflictMode::UseBackup => None,
                    ResolveConflictMode::Rename => build_renamed_rel_path(&s.rel_path, &args.suffix)
                        .ok()
                        .map(|(nr, _, _)| format!("-> {nr}")),
                    ResolveConflictMode::Quarantine | ResolveConflictMode::Trash => {
                        unreachable!("handled by cmd_conflict_remove_src");
                    }
                };
                ResolveConflictBatchItem {
                    rel_path: s.rel_path.clone(),
                    src_byte_size: s.byte_size,
                    dst_byte_size: d.byte_size,
                    src_resolution: format_resolution(s.width, s.height),
                    dst_resolution: format_resolution(d.width, d.height),
                    status: "would_resolve".to_string(),
                    detail,
                }
            })
            .collect();
        items.extend(skipped_items);

        let report = ResolveConflictBatchReport {
            dry_run: args.dry_run,
            mode: args.mode,
            src_storage_id,
            dst_storage_id,
            path_prefix: effective_prefix,
            total_conflicts,
            eligible: eligible_pairs.len(),
            resolved: 0,
            skipped_src_not_smaller: total_conflicts.saturating_sub(eligible_pairs.len()),
            failed: 0,
            quarantine_bytes,
            restore_bytes,
            items,
        };
        print_resolve_conflict_batch_report(
            &report,
            args.limit,
            quarantine_root.is_some(),
            format,
        )?;
        return Ok(());
    }

    if !args.yes && matches!(format, OutputFormat::Text) {
        println!(
            "=== Batch Resolve Conflict ({:?}) ===",
            args.mode
        );
        println!("  対象ストレージ : {} <- {}", src_storage_id, dst_storage_id);
        if let Some(ref pfx) = effective_prefix {
            println!("  パスプレフィックス: {}", pfx);
        }
        println!(
            "  検出衝突件数   : {} 件（実行対象 {} 件 / src>=dst 安全スキップ {} 件）",
            total_conflicts,
            eligible_pairs.len(),
            skipped_items.len()
        );
        if args.mode == ResolveConflictMode::UseBackup {
            println!(
                "  隔離退避容量   : {}  /  原本復元コピー容量: {}",
                human_bytes(quarantine_bytes),
                human_bytes(restore_bytes)
            );
            if let Some(ref qr) = quarantine_root {
                println!("  隔離フォルダ   : {}", qr.display());
            }
        }
        print!(
            "\n{} 件の衝突を一括解決しますか？ [y/N]: ",
            eligible_pairs.len()
        );
        io::stdout().flush()?;
        let mut line = String::new();
        io::stdin().read_line(&mut line)?;
        let ans = line.trim().to_ascii_lowercase();
        if ans != "y" && ans != "yes" {
            println!("キャンセルしました。変更は行っていません。");
            return Ok(());
        }
    }

    let op_group_id = format!("resolve-conflict-batch-{}", chrono::Utc::now().timestamp_millis());
    let pb = if quiet {
        ProgressBar::hidden()
    } else {
        let p = ProgressBar::with_draw_target(
            Some(eligible_pairs.len() as u64),
            ProgressDrawTarget::stderr(),
        );
        p.set_style(
            ProgressStyle::with_template(
                "[{elapsed_precise}] conflict {pos}/{len} ({percent}%) {msg}",
            )
            .unwrap_or_else(|_| ProgressStyle::default_bar()),
        );
        p
    };

    let mut resolved = 0usize;
    let mut failed = 0usize;
    let mut items: Vec<ResolveConflictBatchItem> = Vec::with_capacity(total_conflicts);

    for (src_detail, dst_detail) in eligible_pairs {
        pb.set_message(src_detail.rel_path.clone());
        let res: Result<Option<String>> = (|| {
            let src_abs = safe_join_rel_path(&src_storage.root, &src_detail.rel_path, false)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if !src_abs.is_file() {
                anyhow::bail!("source file missing on disk: {}", src_abs.display());
            }

            match args.mode {
                ResolveConflictMode::UseBackup => {
                    let dst_abs = safe_join_rel_path(&dst_storage.root, &dst_detail.rel_path, false)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    if !dst_abs.is_file() {
                        anyhow::bail!("backup file missing on disk: {}", dst_abs.display());
                    }
                    let q_root = quarantine_root.as_ref().context("quarantine root missing")?;
                    let q_rel = format!("{op_group_id}/{src_storage_id}/{}", src_detail.rel_path);
                    let quarantine_abs = safe_join_rel_path(q_root, &q_rel, false)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;

                    let src_algo =
                        hash_algo_from_str(src_detail.hash_algo.as_deref(), cfg.hash.algorithm);
                    let dst_algo =
                        hash_algo_from_str(dst_detail.hash_algo.as_deref(), cfg.hash.algorithm);
                    let src_disk_hash = hash_file(&src_abs, src_algo, false)?.hash_hex;
                    if let Some(ref expected) = src_detail.hash_hex {
                        if !expected.eq_ignore_ascii_case(&src_disk_hash) {
                            anyhow::bail!("source hash mismatch on disk vs catalog");
                        }
                    }
                    let dst_disk_hash = hash_file(&dst_abs, dst_algo, false)?.hash_hex;
                    if let Some(ref expected) = dst_detail.hash_hex {
                        if !expected.eq_ignore_ascii_case(&dst_disk_hash) {
                            anyhow::bail!("backup hash mismatch on disk vs catalog");
                        }
                    }

                    let journal_id = db.insert_journal_entry(&JournalEntryInput {
                        op_group_id: op_group_id.clone(),
                        op_type: "resolve_conflict".to_string(),
                        state: "planned".to_string(),
                        host_id: Some(cfg.host.id.clone()),
                        asset_id: dst_detail.asset_id,
                        file_id: Some(src_detail.file_id),
                        src_storage_id: Some(dst_storage_id.clone()),
                        src_rel_path: Some(dst_detail.rel_path.clone()),
                        dst_storage_id: Some(src_storage_id.clone()),
                        dst_rel_path: Some(src_detail.rel_path.clone()),
                        expected_algo: Some(dst_algo.as_str().to_string()),
                        expected_hash: Some(dst_disk_hash.clone()),
                        actual_hash: None,
                        byte_size: Some(dst_detail.byte_size),
                        error_message: None,
                    })?;

                    let q_copy = verified_copy_file(
                        &src_abs,
                        &quarantine_abs,
                        src_algo,
                        Some(&src_disk_hash),
                        false,
                    );
                    if !matches!(q_copy.status, CopyStatus::Copied | CopyStatus::SkippedIdentical) {
                        let msg = format!(
                            "quarantine copy failed (status={:?}): {}",
                            q_copy.status,
                            q_copy.detail.as_deref().unwrap_or("")
                        );
                        let _ = db.update_journal_state(
                            journal_id,
                            "failed",
                            q_copy.hash_hex.as_deref(),
                            Some(&msg),
                        );
                        anyhow::bail!("{msg}");
                    }

                    std::fs::remove_file(&src_abs)?;

                    let restore_copy = verified_copy_file(
                        &dst_abs,
                        &src_abs,
                        dst_algo,
                        Some(&dst_disk_hash),
                        false,
                    );
                    if restore_copy.status != CopyStatus::Copied {
                        let _ = verified_copy_file(
                            &quarantine_abs,
                            &src_abs,
                            src_algo,
                            Some(&src_disk_hash),
                            false,
                        );
                        let msg = format!(
                            "backup copy verification failed (status={:?}): {}",
                            restore_copy.status,
                            restore_copy.detail.as_deref().unwrap_or("")
                        );
                        let _ = db.update_journal_state(
                            journal_id,
                            "failed",
                            restore_copy.hash_hex.as_deref(),
                            Some(&msg),
                        );
                        anyhow::bail!("{msg}");
                    }

                    let new_meta = std::fs::metadata(&src_abs)?;
                    let new_byte_size = new_meta.len() as i64;
                    let new_mtime_ns = new_meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos() as i64)
                        .unwrap_or(dst_detail.mtime_ns);
                    let src_content_id = src_detail
                        .content_id
                        .context("source file has no content_id")?;

                    let qrec_id = db.commit_conflict_replace_from_backup(
                        &QuarantineRecordInput {
                            file_id: src_detail.file_id,
                            asset_id: src_detail.asset_id,
                            content_id: src_content_id,
                            orig_storage_id: src_storage_id.clone(),
                            orig_rel_path: src_detail.rel_path.clone(),
                            orig_role: src_detail.role.clone(),
                            quarantine_path: quarantine_abs.to_string_lossy().into_owned(),
                            hash_algo: src_algo.as_str().to_string(),
                            hash_hex: src_disk_hash,
                            byte_size: src_detail.byte_size,
                            reason: format!(
                                "resolve-conflict: replaced from {}",
                                fmt_vault_path(&dst_storage_id, &dst_detail.rel_path)
                            ),
                        },
                        src_detail.file_id,
                        dst_detail.content_id,
                        dst_detail.asset_id,
                        new_byte_size,
                        new_mtime_ns,
                        journal_id,
                        restore_copy.hash_hex.as_deref().unwrap_or(&dst_disk_hash),
                        None,
                    )?;
                    Ok(Some(format!("quarantine #{qrec_id}")))
                }
                ResolveConflictMode::Rename => {
                    let (new_rel_path, new_file_name, new_file_stem) =
                        build_renamed_rel_path(&src_detail.rel_path, &args.suffix)?;
                    let new_abs = safe_join_rel_path(&src_storage.root, &new_rel_path, false)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    if new_abs.exists()
                        || db
                            .get_file_conflict_detail(&src_storage_id, &new_rel_path)?
                            .is_some()
                    {
                        anyhow::bail!("destination already exists: {new_rel_path}");
                    }
                    let journal_id = db.insert_journal_entry(&JournalEntryInput {
                        op_group_id: op_group_id.clone(),
                        op_type: "resolve_conflict".to_string(),
                        state: "planned".to_string(),
                        host_id: Some(cfg.host.id.clone()),
                        asset_id: src_detail.asset_id,
                        file_id: Some(src_detail.file_id),
                        src_storage_id: Some(src_storage_id.clone()),
                        src_rel_path: Some(src_detail.rel_path.clone()),
                        dst_storage_id: Some(src_storage_id.clone()),
                        dst_rel_path: Some(new_rel_path.clone()),
                        expected_algo: src_detail.hash_algo.clone(),
                        expected_hash: src_detail.hash_hex.clone(),
                        actual_hash: src_detail.hash_hex.clone(),
                        byte_size: Some(src_detail.byte_size),
                        error_message: None,
                    })?;
                    std::fs::rename(&src_abs, &new_abs)?;
                    db.commit_conflict_rename_src(
                        src_detail.file_id,
                        &src_storage_id,
                        &new_rel_path,
                        &new_file_name,
                        &new_file_stem,
                        journal_id,
                        None,
                    )?;
                    Ok(Some(format!("-> {new_rel_path}")))
                }
                ResolveConflictMode::Quarantine | ResolveConflictMode::Trash => {
                    unreachable!("handled by cmd_conflict_remove_src");
                }
            }
        })();

        match res {
            Ok(detail) => {
                resolved += 1;
                items.push(ResolveConflictBatchItem {
                    rel_path: src_detail.rel_path,
                    src_byte_size: src_detail.byte_size,
                    dst_byte_size: dst_detail.byte_size,
                    src_resolution: format_resolution(src_detail.width, src_detail.height),
                    dst_resolution: format_resolution(dst_detail.width, dst_detail.height),
                    status: "resolved".to_string(),
                    detail,
                });
            }
            Err(err) => {
                failed += 1;
                items.push(ResolveConflictBatchItem {
                    rel_path: src_detail.rel_path,
                    src_byte_size: src_detail.byte_size,
                    dst_byte_size: dst_detail.byte_size,
                    src_resolution: format_resolution(src_detail.width, src_detail.height),
                    dst_resolution: format_resolution(dst_detail.width, dst_detail.height),
                    status: "failed".to_string(),
                    detail: Some(err.to_string()),
                });
            }
        }
        pb.inc(1);
    }
    pb.finish_and_clear();

    if resolved > 0 {
        refresh_summaries_with_spinner(&db, quiet);
    }

    let skipped_cnt = skipped_items.len();
    items.extend(skipped_items);

    let report = ResolveConflictBatchReport {
        dry_run: false,
        mode: args.mode,
        src_storage_id,
        dst_storage_id,
        path_prefix: effective_prefix,
        total_conflicts,
        eligible: resolved + failed,
        resolved,
        skipped_src_not_smaller: skipped_cnt,
        failed,
        quarantine_bytes,
        restore_bytes,
        items,
    };
    print_resolve_conflict_batch_report(&report, args.limit, quarantine_root.is_some(), format)?;
    Ok(())
}

pub(crate) fn print_resolve_conflict_batch_report(
    report: &ResolveConflictBatchReport,
    limit: usize,
    has_quarantine_dest: bool,
    format: OutputFormat,
) -> Result<()> {
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(report)?),
        OutputFormat::Jsonl => {
            for item in &report.items {
                println!("{}", serde_json::to_string(item)?);
            }
        }
        OutputFormat::Text => {
            let prefix = if report.dry_run { "[dry-run] " } else { "" };
            let pfx_note = report
                .path_prefix
                .as_deref()
                .map(|p| format!("  prefix={p}"))
                .unwrap_or_default();
            println!(
                "{prefix}Batch conflict ({:?}): {} <- {}{}",
                report.mode, report.src_storage_id, report.dst_storage_id, pfx_note
            );
            println!(
                "  total_conflicts={}  eligible={}  resolved={}  skipped_src_not_smaller={}  failed={}",
                report.total_conflicts,
                report.eligible,
                report.resolved,
                report.skipped_src_not_smaller,
                report.failed
            );
            if report.mode == ResolveConflictMode::UseBackup && report.eligible > 0 {
                println!(
                    "  quarantine_bytes={}  restore_bytes={}",
                    human_bytes(report.quarantine_bytes),
                    human_bytes(report.restore_bytes)
                );
            }
            if !report.items.is_empty() {
                let show_n = if limit == 0 {
                    report.items.len()
                } else {
                    limit.min(report.items.len())
                };
                println!("\nItems (showing {} of {}):", show_n, report.items.len());
                for it in report.items.iter().take(show_n) {
                    let detail = it
                        .detail
                        .as_deref()
                        .map(|d| format!("  ({d})"))
                        .unwrap_or_default();
                    println!(
                        "  - [{}] {}  target={} ({}) <- backup={} ({}){}",
                        it.status,
                        it.rel_path,
                        human_bytes(it.src_byte_size.max(0) as u64),
                        it.src_resolution.as_deref().unwrap_or("-"),
                        human_bytes(it.dst_byte_size.max(0) as u64),
                        it.dst_resolution.as_deref().unwrap_or("-"),
                        detail
                    );
                }
            }
            if report.dry_run && report.eligible > 0 {
                if report.mode == ResolveConflictMode::UseBackup && !has_quarantine_dest {
                    println!(
                        "\nRun without `--dry-run` and pass `--quarantine-dir <DIR>` (or configure a `tier = \"quarantine\"` storage) to apply."
                    );
                } else {
                    println!("\nRun without `--dry-run` to apply.");
                }
            }
        }
    }
    Ok(())
}


