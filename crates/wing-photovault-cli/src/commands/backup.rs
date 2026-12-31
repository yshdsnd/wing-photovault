mod render;
mod restore;
mod sync;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;
use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::model::{BackupMode, StorageTier};

use crate::cli::{BackupArgs, OutputFormat};
use crate::common::resolve_storage_and_path_target;

pub(crate) use restore::cmd_backup_restore;
pub(crate) use sync::{cmd_sync_backup, SyncBackupOpts, SyncBackupReport};

#[derive(Debug, Serialize)]
pub(crate) struct BackupCommandReport {
    pub(crate) dry_run: bool,
    pub(crate) targets: Vec<SyncBackupReport>,
}

/// Group online writable Managed Backups by `backup_domain` (ordered by priority DESC within each domain)
/// so sharded multi-NAS backup lines write to one active shard at a time and automatically spill over
/// to the next shard in the same `backup_domain` when `min_free_gb` is reached.
pub(super) fn group_online_backup_shards<'a>(
    online_targets: Vec<&'a StorageConfig>,
) -> (Vec<String>, HashMap<String, Vec<&'a StorageConfig>>) {
    let mut domain_order: Vec<String> = Vec::new();
    let mut by_domain: HashMap<String, Vec<&'a StorageConfig>> = HashMap::new();
    for st in online_targets {
        let dom = st.effective_backup_domain().to_string();
        if !by_domain.contains_key(&dom) {
            domain_order.push(dom.clone());
        }
        by_domain.entry(dom).or_default().push(st);
    }
    for list in by_domain.values_mut() {
        list.sort_by_key(|a| std::cmp::Reverse(a.effective_priority()));
    }
    (domain_order, by_domain)
}

pub(crate) fn cmd_backup(
    config_path: &Path,
    args: &BackupArgs,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    if let Some(restore_spec) = args.restore.as_deref() {
        return cmd_backup_restore(config_path, restore_spec, args, quiet, format);
    }

    let (resolved_from, resolved_prefix) =
        resolve_storage_and_path_target(config_path, args.target.as_deref(), None, None)?;
    let to_filter = args.to.as_deref();
    let from_filter = resolved_from.as_deref();
    let from_path_prefix = resolved_prefix.as_deref();
    let include_sidecars = !args.no_sidecars;
    let limit = (args.limit > 0).then_some(args.limit);

    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;

    if let Some(t) = to_filter {
        if let Some(st) = cfg.storages.iter().find(|s| s.id == t) {
            if st.sealed {
                anyhow::bail!(
                    "指定されたバックアップ先 '{}' は `sealed = true` で新規書き込み凍結中です（既存データ参照や `--restore` 元としてのみ有効）",
                    st.id
                );
            }
        }
    }

    let managed_backups: Vec<&StorageConfig> = cfg
        .storages
        .iter()
        .filter(|s| {
            s.tier == StorageTier::Backup
                && s.backup_mode == BackupMode::Managed
                && s.allows_backup_write()
                && to_filter.map(|t| s.id == t).unwrap_or(true)
        })
        .collect();

    if managed_backups.is_empty() {
        if let Some(t) = to_filter {
            anyhow::bail!(
                "指定されたバックアップ先 '{}' は書き込み可能な Managed Backup として設定されていません（wingpv setup で確認してください）",
                t
            );
        }
        anyhow::bail!(
            "書き込み可能な（非 sealed）Managed Backup ストレージが設定されていません（wingpv setup でバックアップ先を登録してください）"
        );
    }

    let mut online_targets: Vec<&StorageConfig> = Vec::new();
    for st in managed_backups {
        if st.root.is_dir() {
            online_targets.push(st);
        } else {
            eprintln!(
                "スキップ: バックアップ先 '{}' はオフラインのためスキップします ({})",
                st.id,
                st.root.display()
            );
        }
    }
    if online_targets.is_empty() {
        anyhow::bail!(
            "オンラインの Managed Backup ストレージが見つかりません。NAS や外付け HDD の接続を確認してください。"
        );
    }

    if !args.dry_run
        && online_targets.len() > 1
        && crate::common::job_session::has_adopted_job()
    {
        crate::common::job_session::reject_adopted_job(
            &cfg,
            "queued worker adoption does not support multi-destination backup; specify a single destination with --to <STORAGE>",
            "UNSUPPORTED_MULTI_SESSION",
        )?;
    }

    let (domain_order, by_domain) = group_online_backup_shards(online_targets);

    // Non-destructive append-only backup: run directly (preview only when `-n/--dry-run` is specified)
    let _ = args.yes;
    let emit_per_target = !matches!(format, OutputFormat::Json);
    let mut reports: Vec<SyncBackupReport> = Vec::new();
    let mut incomplete = false;
    for dom in &domain_order {
        let shards = &by_domain[dom];
        for (idx, st) in shards.iter().enumerate() {
            if matches!(format, OutputFormat::Text) {
                if args.dry_run {
                    println!(
                        "=== バックアップ予定プレビュー -> [{}] (domain={}) ===",
                        st.id, dom
                    );
                } else {
                    println!("=== バックアップ実行 -> [{}] (domain={}) ===", st.id, dom);
                }
            }
            let rep = cmd_sync_backup(
                config_path,
                SyncBackupOpts {
                    dst_storage_id: &st.id,
                    from_storage_id: from_filter,
                    from_path_prefix,
                    path_contains: args.path_contains.as_deref(),
                    path_regex: args.path_regex.as_deref(),
                    include_sidecars,
                    skip_exported: args.skip_exported,
                    limit,
                    cooldown_every: args.cooldown_every,
                    cooldown_secs: args.cooldown_secs,
                    ac_power_only: args.ac_power_only,
                    dry_run: args.dry_run,
                    quiet,
                    emit_output: emit_per_target,
                },
                format,
            )?;
            let hit_min_free = rep.stopped_min_free_gb;
            let remaining_skipped = rep.skipped_min_free_gb;
            // A full shard is recoverable when another shard can take over.
            incomplete |= rep.has_failures() || (hit_min_free && idx + 1 == shards.len());
            reports.push(rep);
            if !hit_min_free {
                break;
            }
            if idx + 1 < shards.len() {
                eprintln!(
                    "通知: '{}' が min_free_gb 下限に到達したため、同一 backup_domain '{}' 内の次ストレージ '{}' へ自動切替します（残り {} 件）",
                    st.id,
                    dom,
                    shards[idx + 1].id,
                    remaining_skipped
                );
            } else {
                eprintln!(
                    "警告: backup_domain '{}' 内の全ストレージが min_free_gb 下限に到達したため安全停止しました（未同期 {} 件）。新しい NAS を追加するか設定を確認してください。",
                    dom,
                    remaining_skipped
                );
            }
        }
    }

    if matches!(format, OutputFormat::Json) {
        let out = BackupCommandReport {
            dry_run: args.dry_run,
            targets: reports,
        };
        crate::common::print_json(&out)?;
    }
    anyhow::ensure!(args.dry_run || !incomplete, "backup incomplete");

    Ok(())
}
