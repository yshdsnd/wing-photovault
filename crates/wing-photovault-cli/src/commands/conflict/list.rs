use std::path::Path;

use anyhow::Result;
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use wing_photovault_core::config::StorageConfig;

use super::diagnose::diagnose_conflict_pair_cached;
use super::report::{
    print_list, ConflictListFolderSummary, ConflictListItem, ConflictListPairSummary,
    ConflictListReport,
};
use super::selection::conflict_pairs;
use crate::cli::OutputFormat;
use crate::common::{catalog, format_resolution, load_config_or_default, start_spinner};

#[allow(clippy::too_many_arguments)]
pub(super) fn cmd_conflict_list(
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
    let db = catalog::preview(&cfg)?;
    let sp = start_spinner(
        quiet || !matches!(format, OutputFormat::Text),
        "同パス内容衝突をカタログから検索中...",
    );
    let filtered = conflict_pairs(&db, &cfg, storage_filter, path_prefix, backup_filter)?;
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
        let bar =
            ProgressBar::with_draw_target(Some(diag_budget as u64), ProgressDrawTarget::stderr());
        bar.set_style(
            ProgressStyle::with_template("{spinner:.cyan} {msg} [{pos}/{len}] ({elapsed_precise})")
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
    let mut online_cache: std::collections::HashMap<String, bool> =
        std::collections::HashMap::new();

    let mut pair_map: std::collections::BTreeMap<(String, String), (usize, usize, usize)> =
        std::collections::BTreeMap::new();
    let mut folder_map: std::collections::BTreeMap<
        (String, String, String),
        (usize, usize, usize),
    > = std::collections::BTreeMap::new();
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
        if only_corrupt && !diag.as_ref().is_some_and(|d| d.source_is_corrupt()) {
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
        let src_has_exif = s.width.is_some()
            || s.height.is_some()
            || s.captured_at.is_some()
            || s.camera_model.is_some();
        let dst_has_exif = d.width.is_some()
            || d.height.is_some()
            || d.captured_at.is_some()
            || d.camera_model.is_some();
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
        .map(
            |((src_storage_id, dst_storage_id), (total, sm, nsm))| ConflictListPairSummary {
                src_storage_id,
                dst_storage_id,
                total_conflicts: total,
                smaller_src_count: sm,
                non_smaller_src_count: nsm,
            },
        )
        .collect();

    let by_folder: Vec<ConflictListFolderSummary> = folder_map
        .into_iter()
        .map(
            |((src_storage_id, dst_storage_id, folder), (total, sm, nsm))| {
                ConflictListFolderSummary {
                    src_storage_id,
                    dst_storage_id,
                    folder,
                    total_conflicts: total,
                    smaller_src_count: sm,
                    non_smaller_src_count: nsm,
                }
            },
        )
        .collect();

    let report = ConflictListReport {
        total_conflicts: items.len(),
        smaller_src_count,
        non_smaller_src_count,
        by_pair,
        by_folder,
        items,
    };
    print_list(&report, limit, format)
}
