//! Route conflict commands and infer missing storage pairs.

mod batch;
mod diagnose;
mod execute;
mod list;
mod remove_src;
mod report;
mod resolve;
mod selection;

use std::path::Path;

use anyhow::Result;

use crate::cli::{ConflictArgs, OutputFormat, ResolveConflictArgs, ResolveConflictMode};
use crate::common::{
    catalog, load_config_or_default, resolve_storage_and_path_target, start_spinner,
};
#[cfg(test)]
pub(crate) use diagnose::diagnose_conflict_pair;
use list::cmd_conflict_list;
use remove_src::cmd_conflict_remove_src;
pub(crate) use resolve::cmd_resolve_conflict;
use selection::{conflict_pairs, is_prefix, normalize_prefix};

pub(crate) fn cmd_conflict(
    config_path: &Path,
    args: &ConflictArgs,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    if args.list && args.resolve.is_some() {
        anyhow::bail!("cannot combine `--list` and `--resolve`");
    }

    let (resolved_storage, resolved_path) =
        resolve_storage_and_path_target(config_path, args.target.as_deref(), None, None)?;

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
    let path_is_prefix = resolved_path.as_deref().is_some_and(is_prefix);
    let is_single = args.journal_id.is_some() || (resolved_path.is_some() && !path_is_prefix);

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
    let effective_prefix = resolved_path.as_deref().map(normalize_prefix);

    if src_st.is_none() || dst_st.is_none() {
        let cfg = load_config_or_default(config_path)?;
        if !cfg.general.db_path.exists() {
            anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
        }
        let db = catalog::preview(&cfg)?;
        let sp = start_spinner(
            quiet || !matches!(format, OutputFormat::Text),
            "同パス内容衝突をカタログから検索中...",
        );
        let pairs = conflict_pairs(
            &db,
            &cfg,
            src_st.as_deref(),
            resolved_path.as_deref(),
            dst_st.as_deref(),
        )?;
        sp.finish_and_clear();
        let distinct_pairs: std::collections::BTreeSet<_> = pairs
            .into_iter()
            .map(|(src, dst)| (src.storage_id, dst.storage_id))
            .collect();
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

#[cfg(test)]
mod tests;
