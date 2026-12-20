//! Read-only health report, recommended actions and `wingpv check` output.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;
use serde::Serialize;
use wing_photovault_core::config::{Config, UiLang};
use wing_photovault_core::model::{BackupMode, StorageTier};
use wing_photovault_db::{Database, JournalFilter};

use crate::cli::OutputFormat;
use crate::common::{catalog, human_bytes, load_config_or_default, start_spinner};

#[derive(Debug, Clone, Serialize)]
pub struct CheckStorageItem {
    pub storage_id: String,
    pub tier: String,
    pub media_type: String,
    pub access_mode: String,
    pub backup_mode: String,
    pub online: bool,
    pub present_files: i64,
    pub missing_files: i64,
    pub present_bytes: i64,
    pub root_path: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct UnbackedByStorage {
    pub storage_id: String,
    pub contents: u64,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RecommendedAction {
    pub command: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckReport {
    pub db_path: String,
    pub total_assets: i64,
    pub total_contents: u64,
    pub total_bytes: u64,
    pub backed_up_contents: u64,
    pub backed_up_percent: f64,
    pub backed_up_2plus_contents: u64,
    pub backed_up_2plus_percent: f64,
    pub unbacked_contents: u64,
    pub unbacked_bytes: u64,
    pub unbacked_by_storage: Vec<UnbackedByStorage>,
    pub missing_files: i64,
    pub recent_failed_journal: usize,
    pub incomplete_journal: usize,
    #[serde(default)]
    pub trash_count: u64,
    #[serde(default)]
    pub trash_bytes: u64,
    #[serde(default)]
    pub trash_expired_count: u64,
    #[serde(default)]
    pub trash_expired_bytes: u64,
    pub storages: Vec<CheckStorageItem>,
    pub recommendations: Vec<RecommendedAction>,
}

pub fn build_check_report_with_options(
    cfg: &Config,
    db: &Database,
    no_cache: bool,
    quiet: bool,
    lang: UiLang,
) -> Result<CheckReport> {
    let sp = start_spinner(
        quiet,
        if lang == UiLang::Ja {
            "カタログ状態を確認中..."
        } else {
            "Checking catalog status..."
        },
    );

    let db_gen = db.catalog_generation().unwrap_or(0);
    let cached_status = if no_cache {
        None
    } else {
        db.read_summary_cache::<wing_photovault_db::StatusReport>("status")?
    };
    let cached_coverage = if no_cache {
        None
    } else {
        db.read_summary_cache::<wing_photovault_db::StorageCoverageReport>("coverage")?
    };

    let mut status = match cached_status {
        Some(s) => s,
        None => {
            sp.set_message(if lang == UiLang::Ja {
                "カタログ統計を集計中..."
            } else {
                "Computing catalog status..."
            });
            let s = db.status_uncached()?;
            if !no_cache {
                Database::try_cache_summary_at_path(&cfg.general.db_path, "status", db_gen, &s);
            }
            s
        }
    };
    db.refresh_storage_observations(&mut status.storages, &cfg.host.id)?;
    let coverage = match cached_coverage {
        Some(c) => c,
        None => {
            sp.set_message(if lang == UiLang::Ja {
                "バックアップ網羅を集計中..."
            } else {
                "Computing backup coverage..."
            });
            let c = db.storage_coverage_matrix_uncached()?;
            if !no_cache {
                Database::try_cache_summary_at_path(&cfg.general.db_path, "coverage", db_gen, &c);
            }
            c
        }
    };

    sp.set_message(if lang == UiLang::Ja {
        "操作ジャーナルの状態を確認中..."
    } else {
        "Checking operation journal..."
    });
    let failed_journal = db.list_journal_entries(&JournalFilter {
        op_type: None,
        state: Some("failed".to_string()),
        incomplete_only: false,
        limit: Some(50),
    })?;
    let incomplete_journal = db.list_journal_entries(&JournalFilter {
        op_type: None,
        state: None,
        incomplete_only: true,
        limit: Some(50),
    })?;

    // Per-storage unbacked breakdown from coverage segments (0 extra SQL queries)
    let mut unbacked_map: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    for seg in &coverage.segments {
        if !seg.has_backup {
            for sid in &seg.storage_ids {
                let entry = unbacked_map.entry(sid.clone()).or_insert((0, 0));
                entry.0 += seg.content_count;
                entry.1 += seg.total_bytes;
            }
        }
    }
    let mut unbacked_by_storage: Vec<UnbackedByStorage> = unbacked_map
        .into_iter()
        .map(|(storage_id, (contents, bytes))| UnbackedByStorage {
            storage_id,
            contents,
            bytes,
        })
        .collect();
    unbacked_by_storage.sort_by_key(|a| std::cmp::Reverse(a.contents));

    let storages: Vec<CheckStorageItem> = status
        .storages
        .iter()
        .map(|row| {
            sp.set_message(if lang == UiLang::Ja {
                format!("ストレージ接続を確認中 ({})...", row.storage_id)
            } else {
                format!("Probing storage ({})...", row.storage_id)
            });
            let cfg_st = cfg.storages.iter().find(|s| s.id == row.storage_id);
            let live_online = cfg_st
                .map(|s| s.root.is_dir())
                .unwrap_or_else(|| Path::new(&row.root_path).is_dir());
            CheckStorageItem {
                storage_id: row.storage_id.clone(),
                tier: row.tier.clone(),
                media_type: row.media_type.clone(),
                access_mode: row.access_mode.clone(),
                backup_mode: row.backup_mode.clone(),
                online: live_online,
                present_files: row.present_files,
                missing_files: row.missing_files,
                present_bytes: row.total_bytes,
                root_path: row.root_path.clone(),
            }
        })
        .collect();
    sp.finish_and_clear();

    let total = coverage.total_contents.max(1) as f64;
    let backed_up_percent = if coverage.total_contents == 0 {
        100.0
    } else {
        (coverage.backed_up_contents as f64 / total) * 100.0
    };
    let backed_up_2plus_percent = if coverage.total_contents == 0 {
        0.0
    } else {
        (coverage.backed_up_2plus_contents as f64 / total) * 100.0
    };

    let mut recommendations = Vec::new();
    let online_managed_backups: Vec<&str> = cfg
        .storages
        .iter()
        .filter(|s| {
            s.tier == StorageTier::Backup
                && s.backup_mode == BackupMode::Managed
                && s.allows_mutation()
                && s.root.is_dir()
        })
        .map(|s| s.id.as_str())
        .collect();

    if coverage.unbacked_contents > 0 {
        if !online_managed_backups.is_empty() {
            recommendations.push(RecommendedAction {
                command: "wingpv backup".to_string(),
                reason: format!(
                    "未バックアップ {} 件 ({}) を {} へ同期",
                    coverage.unbacked_contents,
                    human_bytes(coverage.unbacked_bytes),
                    online_managed_backups.join(", ")
                ),
            });
        } else {
            recommendations.push(RecommendedAction {
                command: "wingpv find --unbacked".to_string(),
                reason: format!(
                    "未バックアップ {} 件 ({}) を確認（オンラインの Managed Backup なし）",
                    coverage.unbacked_contents,
                    human_bytes(coverage.unbacked_bytes)
                ),
            });
        }
    }
    if status.total_missing_files > 0 {
        recommendations.push(RecommendedAction {
            command: "wingpv find --presence missing".to_string(),
            reason: format!(
                "missing {} 件を確認（不要なら wingpv missing --prune -n）",
                status.total_missing_files
            ),
        });
    }
    if !failed_journal.is_empty() {
        recommendations.push(RecommendedAction {
            command: "wingpv journal --state failed".to_string(),
            reason: format!(
                "直近の conflict / エラー {} 件の対処ヒントを確認（解消済み整理: wingpv journal --resolve-failed -n）",
                failed_journal.len()
            ),
        });
    }
    if !incomplete_journal.is_empty() {
        recommendations.push(RecommendedAction {
            command: "wingpv journal --recover -n".to_string(),
            reason: format!(
                "未完了ジャーナル {} 件を確認・安全解消（一覧: wingpv journal --incomplete）",
                incomplete_journal.len()
            ),
        });
    }
    let trash_summary = db.trash_summary(&chrono::Utc::now().to_rfc3339())?;
    if trash_summary.expired_count > 0 {
        recommendations.push(RecommendedAction {
            command: "wingpv trash --clean --expired -n".to_string(),
            reason: format!(
                "保持期限超過のゴミ箱ファイル {} 件（{}）を確認・完全削除",
                trash_summary.expired_count,
                human_bytes(trash_summary.expired_bytes)
            ),
        });
    }
    if recommendations.is_empty() {
        recommendations.push(RecommendedAction {
            command: "wingpv stats storage".to_string(),
            reason: "異常なし — ストレージ横断分布の詳細を見る".to_string(),
        });
    }

    Ok(CheckReport {
        db_path: cfg.general.db_path.to_string_lossy().into_owned(),
        total_assets: status.total_assets,
        total_contents: coverage.total_contents,
        total_bytes: coverage.total_bytes,
        backed_up_contents: coverage.backed_up_contents,
        backed_up_percent,
        backed_up_2plus_contents: coverage.backed_up_2plus_contents,
        backed_up_2plus_percent,
        unbacked_contents: coverage.unbacked_contents,
        unbacked_bytes: coverage.unbacked_bytes,
        unbacked_by_storage,
        missing_files: status.total_missing_files,
        recent_failed_journal: failed_journal.len(),
        incomplete_journal: incomplete_journal.len(),
        trash_count: trash_summary.trashed_count,
        trash_bytes: trash_summary.trashed_bytes,
        trash_expired_count: trash_summary.expired_count,
        trash_expired_bytes: trash_summary.expired_bytes,
        storages,
        recommendations,
    })
}

pub fn cmd_check(
    config_path: &Path,
    details: bool,
    no_cache: bool,
    quiet: bool,
    lang: UiLang,
    format: OutputFormat,
) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        if lang == UiLang::Ja {
            anyhow::bail!(
                "データベースが見つかりません: {}（まず `wingpv setup` または `wingpv db init` を実行してください）",
                cfg.general.db_path.display()
            );
        } else {
            anyhow::bail!(
                "Database does not exist: {} (run `wingpv setup` or `wingpv db init` first)",
                cfg.general.db_path.display()
            );
        }
    }
    let db = catalog::read_only(&cfg)?;
    let report = build_check_report_with_options(&cfg, &db, no_cache, quiet, lang)?;

    match format {
        OutputFormat::Json => crate::common::print_json(&report)?,
        OutputFormat::Jsonl => println!("{}", serde_json::to_string(&report)?),
        OutputFormat::Text => {
            if lang == UiLang::Ja {
                println!("WING PhotoVault ヘルスチェック  (DB: {})", report.db_path);
                println!(
                    "総アセット: {} / ユニークコンテンツ: {} ({})\n",
                    report.total_assets,
                    report.total_contents,
                    human_bytes(report.total_bytes)
                );
                println!("ストレージ");
            } else {
                println!("WING PhotoVault Health Check  (DB: {})", report.db_path);
                println!(
                    "Assets: {} / Unique contents: {} ({})\n",
                    report.total_assets,
                    report.total_contents,
                    human_bytes(report.total_bytes)
                );
                println!("Storages");
            }
            for s in &report.storages {
                let mark = if s.online { "OK" } else { "--" };
                let state = if s.online { "online " } else { "offline" };
                if details {
                    println!(
                        "  [{}] {:<18} {:<7} {} {:>8} files {:>10}  ({})",
                        mark,
                        s.storage_id,
                        s.tier,
                        state,
                        s.present_files,
                        human_bytes(s.present_bytes.max(0) as u64),
                        s.root_path
                    );
                } else {
                    println!(
                        "  [{}] {:<18} {:<7} {} {:>8} files {:>10}",
                        mark,
                        s.storage_id,
                        s.tier,
                        state,
                        s.present_files,
                        human_bytes(s.present_bytes.max(0) as u64),
                    );
                }
            }

            let breakdown: Vec<String> = report
                .unbacked_by_storage
                .iter()
                .take(if details { 20 } else { 4 })
                .map(|u| format!("{} {}", u.storage_id, u.contents))
                .collect();

            if lang == UiLang::Ja {
                println!("\nバックアップ状況");
                println!(
                    "  バックアップ済み   : {:>5.1}%  (2 つ以上の障害ドメイン: {:.1}%)",
                    report.backed_up_percent, report.backed_up_2plus_percent
                );
                if report.unbacked_contents == 0 {
                    println!("  未バックアップ     : 0 件（すべてバックアップ済み）");
                } else {
                    println!(
                        "  未バックアップ     : {} 件 / {}  ({})",
                        report.unbacked_contents,
                        human_bytes(report.unbacked_bytes),
                        breakdown.join(", ")
                    );
                }

                println!("\n注意が必要な項目");
                println!(
                    "  missing            : {} 件{}",
                    report.missing_files,
                    if report.missing_files > 0 {
                        "  -> wingpv find --presence missing"
                    } else {
                        ""
                    }
                );
                println!(
                    "  直近 failed/conflict: {} 件{}",
                    report.recent_failed_journal,
                    if report.recent_failed_journal > 0 {
                        "  -> wingpv journal --state failed"
                    } else {
                        ""
                    }
                );
                println!(
                    "  未完了ジャーナル   : {} 件{}",
                    report.incomplete_journal,
                    if report.incomplete_journal > 0 {
                        "  -> wingpv journal --incomplete"
                    } else {
                        ""
                    }
                );
                if report.trash_count > 0 || report.trash_expired_count > 0 {
                    let exp_note = if report.trash_expired_count > 0 {
                        format!(
                            "（うち保持期限超過 {} 件 / {} -> wingpv trash --clean --expired -n）",
                            report.trash_expired_count,
                            human_bytes(report.trash_expired_bytes)
                        )
                    } else {
                        "  -> wingpv trash".to_string()
                    };
                    println!(
                        "  ゴミ箱 (trash)     : {} 件 ({}){}",
                        report.trash_count,
                        human_bytes(report.trash_bytes),
                        exp_note
                    );
                }

                println!("\nおすすめの次の操作");
            } else {
                println!("\nBackup Coverage");
                println!(
                    "  Backed up          : {:>5.1}%  (2+ failure domains: {:.1}%)",
                    report.backed_up_percent, report.backed_up_2plus_percent
                );
                if report.unbacked_contents == 0 {
                    println!("  Unbacked           : 0 (all backed up)");
                } else {
                    println!(
                        "  Unbacked           : {} files / {}  ({})",
                        report.unbacked_contents,
                        human_bytes(report.unbacked_bytes),
                        breakdown.join(", ")
                    );
                }

                println!("\nAttention Items");
                println!(
                    "  missing            : {}{}",
                    report.missing_files,
                    if report.missing_files > 0 {
                        "  -> wingpv find --presence missing"
                    } else {
                        ""
                    }
                );
                println!(
                    "  recent failed      : {}{}",
                    report.recent_failed_journal,
                    if report.recent_failed_journal > 0 {
                        "  -> wingpv journal --state failed"
                    } else {
                        ""
                    }
                );
                println!(
                    "  incomplete journal : {}{}",
                    report.incomplete_journal,
                    if report.incomplete_journal > 0 {
                        "  -> wingpv journal --incomplete"
                    } else {
                        ""
                    }
                );

                println!("\nRecommended Next Actions");
            }

            for (i, rec) in report.recommendations.iter().enumerate() {
                println!("  {}. {:<32} {}", i + 1, rec.command, rec.reason);
            }
        }
    }
    Ok(())
}
