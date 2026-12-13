use crate::cli::*;
use crate::common::*;
use crate::ui;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;
use wing_photovault_core::copy::find_wingpv_copy_tmp_files;
use wing_photovault_db::{
    Database,
    JournalFilter,
    JournalState,
};

pub(crate) struct FailedJournalDiagnosis {
    pub(crate) auto_resolvable: bool,
    pub(crate) auto_resolve_reason: Option<String>,
    pub(crate) hint: String,
}

pub(crate) fn diagnose_failed_journal_entry(
    db: &Database,
    row: &wing_photovault_db::JournalRow,
) -> Result<FailedJournalDiagnosis> {
    // 1. Already satisfied at the exact destination path with matching hash
    if let (Some(dst_st), Some(dst_rel)) =
        (row.dst_storage_id.as_deref(), row.dst_rel_path.as_deref())
    {
        if db.has_present_file_at(dst_st, dst_rel, row.expected_hash.as_deref())? {
            return Ok(FailedJournalDiagnosis {
                auto_resolvable: true,
                auto_resolve_reason: Some(
                    "destination already present in catalog with matching hash".to_string(),
                ),
                hint: "解消済み（宛先に同一ファイル存在）: `wingpv journal --resolve-failed` でクローズできます".to_string(),
            });
        }
        // 2. Matching content hash already exists elsewhere on the destination storage (e.g. renamed)
        if let Some(hash) = row.expected_hash.as_deref() {
            if db.has_present_content_hash_on_storage(dst_st, hash)? {
                return Ok(FailedJournalDiagnosis {
                    auto_resolvable: true,
                    auto_resolve_reason: Some(
                        "matching content hash already present on destination storage".to_string(),
                    ),
                    hint: "解消済み（宛先ストレージの別パスに同一ハッシュ存在）: `wingpv journal --resolve-failed` でクローズできます".to_string(),
                });
            }
        }
    }

    // 3. Source file was linked as derivative (exported) or removed/quarantined
    if matches!(row.op_type.as_str(), "backup" | "copy") {
        if let (Some(src_st), Some(src_rel)) =
            (row.src_storage_id.as_deref(), row.src_rel_path.as_deref())
        {
            match db.get_file_role_and_presence(src_st, src_rel)? {
                Some((role, _)) if role == "exported" => {
                    return Ok(FailedJournalDiagnosis {
                        auto_resolvable: true,
                        auto_resolve_reason: Some(
                            "source file was linked as derivative (role=exported)".to_string(),
                        ),
                        hint: "解消済み（派生JPEGとして統合済み）: `wingpv journal --resolve-failed` でクローズできます".to_string(),
                    });
                }
                Some((_, presence)) if presence != "present" => {
                    return Ok(FailedJournalDiagnosis {
                        auto_resolvable: true,
                        auto_resolve_reason: Some(format!(
                            "source file is no longer present in catalog (presence={presence})"
                        )),
                        hint: "解消済み（元ファイルは隔離/削除済み）: `wingpv journal --resolve-failed` でクローズできます".to_string(),
                    });
                }
                None => {
                    return Ok(FailedJournalDiagnosis {
                        auto_resolvable: true,
                        auto_resolve_reason: Some(
                            "source file record no longer exists in catalog".to_string(),
                        ),
                        hint: "解消済み（元ファイルはカタログから削除済み）: `wingpv journal --resolve-failed` でクローズできます".to_string(),
                    });
                }
                _ => {}
            }
        }
    }

    // 4. Not yet auto-resolved: classify root cause and provide actionable guidance
    let err_lower = row
        .error_message
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_jpeg = row
        .src_rel_path
        .as_deref()
        .or(row.dst_rel_path.as_deref())
        .map(|p| {
            let l = p.to_ascii_lowercase();
            l.ends_with(".jpg") || l.ends_with(".jpeg")
        })
        .unwrap_or(false);

    let hint = if row.op_type.eq_ignore_ascii_case("quarantine") {
        format!(
            "隔離失敗（元ファイルは安全に保持されています）: 隔離先の空き容量・権限を確認して再実行、または不要なら `wingpv journal --ignore {}` で無視してください",
            row.id
        )
    } else if row.op_type.eq_ignore_ascii_case("restore") {
        format!(
            "復元失敗: 元パスに別ファイルが既に存在する場合は退避してから `wingpv quarantine --restore` を再実行、不要なら `wingpv journal --ignore {}` で無視してください",
            row.id
        )
    } else if err_lower.contains("different size/content")
        || err_lower.contains("different content")
        || err_lower.contains("conflict")
        || err_lower.contains("refusing overwrite")
    {
        if is_jpeg {
            format!(
                "同名・内容違いの衝突: 宛先原本で差し替え(元は隔離)→ `wingpv conflict --journal-id {} --resolve use-backup -n` / 元を別名で残す→ `--resolve rename --suffix _picasa -n`（派生物統合: `derivatives --candidates` / 無視: `journal --ignore {}`）",
                row.id, row.id
            )
        } else {
            format!(
                "同名・別内容の衝突: 宛先原本で差し替え(元は隔離)→ `wingpv conflict --journal-id {} --resolve use-backup -n` / 元を別名で残す→ `--resolve rename -n`（無視: `journal --ignore {}`）",
                row.id, row.id
            )
        }
    } else if err_lower.contains("no space")
        || err_lower.contains("disk full")
        || err_lower.contains("os error 112")
        || err_lower.contains("os error 28")
        || err_lower.contains("空き容量")
    {
        "ディスク容量不足: 宛先ストレージの空き容量を確保してから再実行すると自動で resolved になります".to_string()
    } else if err_lower.contains("permission denied")
        || err_lower.contains("access is denied")
        || err_lower.contains("アクセスが拒否")
        || err_lower.contains("os error 5")
        || err_lower.contains("os error 32")
        || err_lower.contains("being used by another process")
    {
        format!(
            "権限エラーまたはファイルロック: 他アプリ（現像ソフト等）を閉じて権限を確認後に再実行してください（無視: `wingpv journal --ignore {}`）",
            row.id
        )
    } else if err_lower.contains("offline")
        || err_lower.contains("inaccessible")
        || err_lower.contains("not found")
        || err_lower.contains("missing")
        || err_lower.contains("timed out")
        || err_lower.contains("network")
    {
        "ストレージオフライン/一時I/Oエラー: 接続後に `wingpv backup`（または `import`）を再実行すると自動で resolved になります".to_string()
    } else if row.op_type.eq_ignore_ascii_case("verify") {
        format!(
            "整合性検証エラー: 他ストレージの健全コピーから復元し `wingpv verify` で再確認後、`wingpv journal --ack {}`（意図的に無視する場合は `--ignore {}`）",
            row.id, row.id
        )
    } else {
        format!(
            "原因に対処して再実行するか、確認済みなら `wingpv journal --ack {}`（無視する場合は `--ignore {}`）",
            row.id, row.id
        )
    };

    Ok(FailedJournalDiagnosis {
        auto_resolvable: false,
        auto_resolve_reason: None,
        hint,
    })
}

pub(crate) fn cmd_journal(config_path: &Path, filter: JournalFilter, format: OutputFormat) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }
    let db = Database::open_read_only(&cfg.general.db_path)?;
    let rows = db.list_journal_entries(&filter)?;

    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&rows)?);
        }
        OutputFormat::Jsonl => {
            for r in &rows {
                println!("{}", serde_json::to_string(r)?);
            }
        }
        OutputFormat::Text => {
            let mut pager = ui::Pager::new();
            if rows.is_empty() {
                pager.line("No operation journal entries found.")?;
            } else {
                pager.line(ui::header(&format!(
                    "Operation Journal ({} entries):",
                    rows.len()
                )))?;
                let mut auto_resolvable_count = 0usize;
                let mut failed_groups: std::collections::BTreeMap<String, (usize, i64, i64)> =
                    std::collections::BTreeMap::new();
                for r in &rows {
                    let src = match (&r.src_storage_id, &r.src_rel_path) {
                        (Some(s), Some(p)) => Some(fmt_vault_path(s, p)),
                        (None, Some(p)) => Some(p.clone()),
                        _ => None,
                    };
                    let dst = match (&r.dst_storage_id, &r.dst_rel_path) {
                        (Some(s), Some(p)) => Some(fmt_vault_path(s, p)),
                        (None, Some(p)) => Some(p.clone()),
                        _ => None,
                    };
                    if !pager.line(format!(
                        "  - {} {} {}  {}",
                        ui::accent(&format!("#{}", r.id)),
                        ui::badge_padded(&r.state, 10),
                        ui::section(&r.op_type),
                        ui::dim(&format!("{}  (group={})", r.updated_at, r.op_group_id))
                    ))? {
                        return Ok(());
                    }
                    if let Some(s) = &src {
                        if !pager.line(format!("      {}", ui::path(s)))? {
                            return Ok(());
                        }
                    }
                    if let Some(d) = &dst {
                        if !pager.line(ui::dim(&format!("      -> {d}")))? {
                            return Ok(());
                        }
                    }
                    if let Some(err) = r.error_message.as_deref() {
                        if !pager.line(ui::err(&format!("      err: {err}")))? {
                            return Ok(());
                        }
                    }
                    if r.state.eq_ignore_ascii_case("failed") {
                        let entry = failed_groups
                            .entry(r.op_group_id.clone())
                            .or_insert((0, r.id, r.id));
                        entry.0 += 1;
                        entry.1 = entry.1.min(r.id);
                        entry.2 = entry.2.max(r.id);
                        if let Ok(diag) = diagnose_failed_journal_entry(&db, r) {
                            if diag.auto_resolvable {
                                auto_resolvable_count += 1;
                            }
                            if !pager.line(ui::dim(&format!("      hint: {}", diag.hint)))? {
                                return Ok(());
                            }
                        }
                    }
                }
                let multi_groups: Vec<_> = failed_groups
                    .into_iter()
                    .filter(|(_, (cnt, _, _))| *cnt >= 2)
                    .collect();
                if !multi_groups.is_empty() {
                    pager.line(format!("\n{}", ui::section("Failed entries grouped by operation:")))?;
                    for (gid, (cnt, min_id, max_id)) in multi_groups {
                        if !pager.line(format!(
                            "  - group={} ({} failed, #{}..#{})",
                            ui::accent(&gid),
                            cnt,
                            min_id,
                            max_id
                        ))? {
                            return Ok(());
                        }
                        if !pager.line(ui::dim(&format!(
                            "      -> `wingpv journal --ack group:{gid} -n` or `--ignore group:{gid} -n`"
                        )))? {
                            return Ok(());
                        }
                    }
                }
                if auto_resolvable_count > 0 {
                    pager.line(ui::dim(&format!(
                        "\nHint: {} failed entry/entries are already resolved in catalog -> run `wingpv journal --resolve-failed -n`",
                        auto_resolvable_count
                    )))?;
                }
            }
        }
    }
    Ok(())
}

/// Parse journal target specifications for `recover --ack` / `--ignore`:
/// - Single ID: `"12"` or `"#12"` (strict: errors if not found or not `failed`)
/// - Range (inclusive, max 10,000): `"10-20"` (non-strict: applies to all `failed` entries in range)
/// - Comma-separated combinations: `"10,12,15-18"`
/// - Operation group: `"group:<op_group_id>"` (expands to all `failed` entries in that group)
pub(crate) fn parse_journal_target_specs(db: &Database, specs: &[String]) -> Result<Vec<(i64, bool)>> {
    const MAX_RANGE_SPAN: i64 = 10_000;
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for raw in specs {
        for part in raw.split(',') {
            let tok = part.trim();
            if tok.is_empty() {
                continue;
            }
            if let Some(group_id) = tok.strip_prefix("group:").or_else(|| tok.strip_prefix("GROUP:"))
            {
                let gid = group_id.trim();
                if gid.is_empty() {
                    anyhow::bail!("invalid journal group spec '{tok}': group ID cannot be empty");
                }
                let ids = db.list_failed_journal_ids_by_group(gid)?;
                if ids.is_empty() {
                    anyhow::bail!("no 'failed' journal entries found in group '{gid}'");
                }
                for id in ids {
                    if seen.insert(id) {
                        out.push((id, false));
                    }
                }
                continue;
            }

            let cleaned = tok.strip_prefix('#').unwrap_or(tok);
            if let Some((a_str, b_str)) = cleaned.split_once('-') {
                let start: i64 = a_str
                    .trim()
                    .strip_prefix('#')
                    .unwrap_or(a_str.trim())
                    .parse()
                    .with_context(|| format!("invalid journal ID range start in '{tok}'"))?;
                let end: i64 = b_str
                    .trim()
                    .strip_prefix('#')
                    .unwrap_or(b_str.trim())
                    .parse()
                    .with_context(|| format!("invalid journal ID range end in '{tok}'"))?;
                if start <= 0 || end < start {
                    anyhow::bail!(
                        "invalid journal ID range '{tok}': expected positive START-END with START <= END"
                    );
                }
                if end - start >= MAX_RANGE_SPAN {
                    anyhow::bail!(
                        "journal ID range '{tok}' exceeds safety limit of {MAX_RANGE_SPAN} entries"
                    );
                }
                for id in start..=end {
                    if seen.insert(id) {
                        out.push((id, false));
                    }
                }
            } else {
                let id: i64 = cleaned
                    .parse()
                    .with_context(|| format!("invalid journal target '{tok}' (expected ID, START-END, or group:<op_group_id>)"))?;
                if id <= 0 {
                    anyhow::bail!("invalid journal ID '{tok}': must be > 0");
                }
                if seen.insert(id) {
                    out.push((id, true));
                }
            }
        }
    }
    Ok(out)
}

pub(crate) struct RecoverOpts<'a> {
    pub(crate) reconcile_incomplete: bool,
    pub(crate) cleanup_tmp: bool,
    pub(crate) storage_filter: Option<&'a str>,
    pub(crate) min_age_mins: u64,
    pub(crate) limit: Option<usize>,
    pub(crate) resolve_failed: bool,
    pub(crate) ack_ids: &'a [String],
    pub(crate) ignore_ids: &'a [String],
    pub(crate) reason: Option<&'a str>,
    pub(crate) dry_run: bool,
}

#[derive(Debug, Serialize)]
pub(crate) struct RecoverJournalAction {
    pub(crate) id: i64,
    pub(crate) op_type: String,
    pub(crate) previous_state: String,
    pub(crate) new_state: String,
    pub(crate) disposition: String,
    pub(crate) destination: Option<String>,
    pub(crate) reason: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct RecoverTmpAction {
    pub(crate) storage_id: String,
    pub(crate) path: String,
    pub(crate) byte_size: u64,
    pub(crate) pid: u32,
    pub(crate) age_mins: u64,
    pub(crate) status: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct RecoverSummary {
    pub(crate) dry_run: bool,
    pub(crate) incomplete_found: usize,
    pub(crate) journal_reconciled: usize,
    pub(crate) journal_superseded: usize,
    pub(crate) journal_interrupted: usize,
    pub(crate) failed_checked: usize,
    pub(crate) failed_resolved: usize,
    pub(crate) failed_acked: usize,
    pub(crate) failed_ignored: usize,
    pub(crate) tmp_scanned_storages: usize,
    pub(crate) tmp_removed: usize,
    pub(crate) tmp_removed_bytes: u64,
    pub(crate) tmp_would_remove: usize,
    pub(crate) tmp_would_remove_bytes: u64,
    pub(crate) tmp_skipped_recent: usize,
    pub(crate) journal_actions: Vec<RecoverJournalAction>,
    pub(crate) tmp_actions: Vec<RecoverTmpAction>,
}

pub(crate) fn cmd_recover(
    config_path: &Path,
    opts: RecoverOpts<'_>,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }
    let mut db = if opts.dry_run {
        Database::open_read_only(&cfg.general.db_path)?
    } else {
        Database::open(&cfg.general.db_path)?
    };

    let sp = start_spinner(quiet, "ジャーナルを確認中...");
    let mut pending_journal_updates: Vec<(i64, JournalState, String)> = Vec::new();
    let incomplete = if opts.reconcile_incomplete {
        db.list_journal_entries(&JournalFilter {
            op_type: None,
            state: None,
            incomplete_only: true,
            limit: opts.limit,
        })?
    } else {
        Vec::new()
    };

    let mut summary = RecoverSummary {
        dry_run: opts.dry_run,
        incomplete_found: incomplete.len(),
        journal_reconciled: 0,
        journal_superseded: 0,
        journal_interrupted: 0,
        failed_checked: 0,
        failed_resolved: 0,
        failed_acked: 0,
        failed_ignored: 0,
        tmp_scanned_storages: 0,
        tmp_removed: 0,
        tmp_removed_bytes: 0,
        tmp_would_remove: 0,
        tmp_would_remove_bytes: 0,
        tmp_skipped_recent: 0,
        journal_actions: Vec::new(),
        tmp_actions: Vec::new(),
    };

    for row in &incomplete {
        let already_present = match (&row.dst_storage_id, &row.dst_rel_path) {
            (Some(dst_st), Some(dst_rel)) => {
                db.has_present_file_at(dst_st, dst_rel, row.expected_hash.as_deref())?
            }
            _ => false,
        };

        let (disposition, reason) = if already_present {
            summary.journal_superseded += 1;
            (
                "superseded".to_string(),
                "recovered: destination already present in catalog (completed by a subsequent run)"
                    .to_string(),
            )
        } else if row.state.eq_ignore_ascii_case("planned") {
            summary.journal_interrupted += 1;
            (
                "interrupted_planned".to_string(),
                "recovered: interrupted while planned (no catalog mutation committed)".to_string(),
            )
        } else {
            summary.journal_interrupted += 1;
            (
                "interrupted_uncommitted".to_string(),
                format!(
                    "recovered: interrupted in state '{}' before DB commit (re-run scan/backup/import if needed)",
                    row.state
                ),
            )
        };

        if !opts.dry_run {
            pending_journal_updates.push((row.id, JournalState::RolledBack, reason.clone()));
            summary.journal_reconciled += 1;
        }

        let destination = match (&row.dst_storage_id, &row.dst_rel_path) {
            (Some(s), Some(p)) => Some(format!("{s}:{p}")),
            (None, Some(p)) => Some(p.clone()),
            _ => None,
        };

        summary.journal_actions.push(RecoverJournalAction {
            id: row.id,
            op_type: row.op_type.clone(),
            previous_state: row.state.clone(),
            new_state: "rolled_back".to_string(),
            disposition,
            destination,
            reason,
        });
    }

    let mut resolved_ids: std::collections::HashSet<i64> = std::collections::HashSet::new();

    if opts.resolve_failed {
        sp.set_message("失敗ジャーナルを取得中...");
        let failed_rows = db.list_journal_entries(&JournalFilter {
            op_type: None,
            state: Some("failed".to_string()),
            incomplete_only: false,
            limit: opts.limit,
        })?;
        summary.failed_checked = failed_rows.len();
        let total_failed = failed_rows.len();
        for (idx, row) in failed_rows.iter().enumerate() {
            if idx == 0 || (idx + 1) % 25 == 0 || idx + 1 == total_failed {
                sp.set_message(format!(
                    "失敗ジャーナルを診断中... ({}/{})",
                    idx + 1,
                    total_failed
                ));
            }
            let diag = diagnose_failed_journal_entry(&db, row)?;
            if !diag.auto_resolvable {
                continue;
            }
            let reason = diag
                .auto_resolve_reason
                .unwrap_or_else(|| "resolved in catalog".to_string());
            let merged_msg = match row.error_message.as_deref() {
                Some(prev) if !prev.is_empty() => format!("{prev} | resolved: {reason}"),
                _ => format!("resolved: {reason}"),
            };
            if !opts.dry_run {
                pending_journal_updates.push((row.id, JournalState::Resolved, merged_msg));
            }
            resolved_ids.insert(row.id);
            summary.failed_resolved += 1;

            let destination = match (&row.dst_storage_id, &row.dst_rel_path) {
                (Some(s), Some(p)) => Some(format!("{s}:{p}")),
                (None, Some(p)) => Some(p.clone()),
                _ => None,
            };
            summary.journal_actions.push(RecoverJournalAction {
                id: row.id,
                op_type: row.op_type.clone(),
                previous_state: row.state.clone(),
                new_state: "resolved".to_string(),
                disposition: "auto_resolved_failed".to_string(),
                destination,
                reason,
            });
        }
    }

    let ack_targets = parse_journal_target_specs(&db, opts.ack_ids)?;
    for (ack_id, strict) in ack_targets {
        if resolved_ids.contains(&ack_id) {
            continue;
        }
        let Some(row) = db.get_journal_entry(ack_id)? else {
            if strict {
                anyhow::bail!("journal entry #{ack_id} not found");
            }
            continue;
        };
        if !row.state.eq_ignore_ascii_case("failed") {
            if strict {
                anyhow::bail!(
                    "journal entry #{ack_id} is in state '{}' (only 'failed' entries can be acknowledged with --ack)",
                    row.state
                );
            }
            continue;
        }
        let reason = match opts.reason.map(str::trim).filter(|s| !s.is_empty()) {
            Some(r) => format!("acknowledged by user: {r}"),
            None => "acknowledged by user via `wingpv journal --ack`".to_string(),
        };
        let merged_msg = match row.error_message.as_deref() {
            Some(prev) if !prev.is_empty() => format!("{prev} | resolved: {reason}"),
            _ => format!("resolved: {reason}"),
        };
        if !opts.dry_run {
            pending_journal_updates.push((row.id, JournalState::Resolved, merged_msg));
        }
        resolved_ids.insert(row.id);
        summary.failed_acked += 1;

        let destination = match (&row.dst_storage_id, &row.dst_rel_path) {
            (Some(s), Some(p)) => Some(format!("{s}:{p}")),
            (None, Some(p)) => Some(p.clone()),
            _ => None,
        };
        summary.journal_actions.push(RecoverJournalAction {
            id: row.id,
            op_type: row.op_type.clone(),
            previous_state: row.state.clone(),
            new_state: "resolved".to_string(),
            disposition: "acked_failed".to_string(),
            destination,
            reason,
        });
    }

    let ignore_targets = parse_journal_target_specs(&db, opts.ignore_ids)?;
    for (ignore_id, strict) in ignore_targets {
        if resolved_ids.contains(&ignore_id) {
            continue;
        }
        let Some(row) = db.get_journal_entry(ignore_id)? else {
            if strict {
                anyhow::bail!("journal entry #{ignore_id} not found");
            }
            continue;
        };
        if !row.state.eq_ignore_ascii_case("failed") {
            if strict {
                anyhow::bail!(
                    "journal entry #{ignore_id} is in state '{}' (only 'failed' entries can be ignored with --ignore)",
                    row.state
                );
            }
            continue;
        }
        let reason = match opts.reason.map(str::trim).filter(|s| !s.is_empty()) {
            Some(r) => format!("ignored by user: {r}"),
            None => "ignored by user via `wingpv journal --ignore`".to_string(),
        };
        let merged_msg = match row.error_message.as_deref() {
            Some(prev) if !prev.is_empty() => format!("{prev} | ignored: {reason}"),
            _ => format!("ignored: {reason}"),
        };
        if !opts.dry_run {
            pending_journal_updates.push((row.id, JournalState::Ignored, merged_msg));
        }
        resolved_ids.insert(row.id);
        summary.failed_ignored += 1;

        let destination = match (&row.dst_storage_id, &row.dst_rel_path) {
            (Some(s), Some(p)) => Some(format!("{s}:{p}")),
            (None, Some(p)) => Some(p.clone()),
            _ => None,
        };
        summary.journal_actions.push(RecoverJournalAction {
            id: row.id,
            op_type: row.op_type.clone(),
            previous_state: row.state.clone(),
            new_state: "ignored".to_string(),
            disposition: "ignored_failed".to_string(),
            destination,
            reason,
        });
    }

    if !opts.dry_run && !pending_journal_updates.is_empty() {
        sp.set_message(format!(
            "ジャーナル更新をコミット中... ({}件)",
            pending_journal_updates.len()
        ));
        let refs: Vec<(i64, JournalState, Option<&str>, Option<&str>)> = pending_journal_updates
            .iter()
            .map(|(id, st, msg)| (*id, *st, None, Some(msg.as_str())))
            .collect();
        db.batch_update_journal_states(&refs)?;
    }

    if opts.cleanup_tmp {
        let current_pid = std::process::id();
        let min_age_secs = opts.min_age_mins.saturating_mul(60);

        for st in &cfg.storages {
            if let Some(filter) = opts.storage_filter {
                if st.id != filter {
                    continue;
                }
            }
            // Fail Closed: never touch read_only / external backup storages or offline roots.
            if !st.allows_mutation() || !st.root.is_dir() {
                continue;
            }
            summary.tmp_scanned_storages += 1;
            sp.set_message(format!("一時ファイル (.tmp) を走査中: {}...", st.id));

            for cand in find_wingpv_copy_tmp_files(&st.root) {
                let age_mins = cand.age_secs / 60;

                if cand.pid == current_pid || cand.age_secs < min_age_secs {
                    summary.tmp_skipped_recent += 1;
                    summary.tmp_actions.push(RecoverTmpAction {
                        storage_id: st.id.clone(),
                        path: cand.path.to_string_lossy().into_owned(),
                        byte_size: cand.byte_size,
                        pid: cand.pid,
                        age_mins,
                        status: "skipped_recent_or_active".to_string(),
                    });
                    continue;
                }

                let status = if opts.dry_run {
                    summary.tmp_would_remove += 1;
                    summary.tmp_would_remove_bytes =
                        summary.tmp_would_remove_bytes.saturating_add(cand.byte_size);
                    "would_remove".to_string()
                } else {
                    match std::fs::remove_file(&cand.path) {
                        Ok(()) => {
                            summary.tmp_removed += 1;
                            summary.tmp_removed_bytes =
                                summary.tmp_removed_bytes.saturating_add(cand.byte_size);
                            "removed".to_string()
                        }
                        Err(err) => format!("failed: {err}"),
                    }
                };

                summary.tmp_actions.push(RecoverTmpAction {
                    storage_id: st.id.clone(),
                    path: cand.path.to_string_lossy().into_owned(),
                    byte_size: cand.byte_size,
                    pid: cand.pid,
                    age_mins,
                    status,
                });
            }
        }
    }

    sp.finish_and_clear();

    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&summary)?),
        OutputFormat::Jsonl => println!("{}", serde_json::to_string(&summary)?),
        OutputFormat::Text => {
            if summary.dry_run {
                println!("=== Recover Dry-Run (no DB or disk changes made) ===");
            } else {
                println!("=== Recover Summary ===");
            }
            println!(
                "Incomplete journal entries : {} (superseded: {}, interrupted: {}, reconciled: {})",
                summary.incomplete_found,
                summary.journal_superseded,
                summary.journal_interrupted,
                summary.journal_reconciled
            );
            for act in &summary.journal_actions {
                let dst = act.destination.as_deref().unwrap_or("-");
                println!(
                    "  - #{} [{} | {} -> {}] ({})  {}",
                    act.id, act.op_type, act.previous_state, act.new_state, act.disposition, dst
                );
            }
            if opts.resolve_failed || !opts.ack_ids.is_empty() || !opts.ignore_ids.is_empty() {
                println!(
                    "Failed journal resolution: checked={}, auto_resolved={}, acked={}, ignored={}",
                    summary.failed_checked,
                    summary.failed_resolved,
                    summary.failed_acked,
                    summary.failed_ignored
                );
            }
            if opts.cleanup_tmp {
                if summary.dry_run {
                    println!(
                        "\nTemp file cleanup (.wingpv-copy-<pid>-<seq>.tmp): scanned {} writable storage(s), would_remove {} ({}), skipped recent/active {}",
                        summary.tmp_scanned_storages,
                        summary.tmp_would_remove,
                        human_bytes(summary.tmp_would_remove_bytes),
                        summary.tmp_skipped_recent
                    );
                } else {
                    println!(
                        "\nTemp file cleanup (.wingpv-copy-<pid>-<seq>.tmp): scanned {} writable storage(s), removed {} ({}), skipped recent/active {}",
                        summary.tmp_scanned_storages,
                        summary.tmp_removed,
                        human_bytes(summary.tmp_removed_bytes),
                        summary.tmp_skipped_recent
                    );
                }
                for t in &summary.tmp_actions {
                    println!(
                        "  - [{}] {} ({}, age={}m, pid={}) {}",
                        t.status,
                        t.storage_id,
                        human_bytes(t.byte_size),
                        t.age_mins,
                        t.pid,
                        t.path
                    );
                }
            }
            if summary.dry_run
                && (summary.incomplete_found > 0
                    || summary.failed_resolved > 0
                    || summary.failed_acked > 0
                    || summary.failed_ignored > 0
                    || !summary.tmp_actions.is_empty())
            {
                println!("\nRun without `--dry-run` to apply recovery.");
            }
        }
    }

    Ok(())
}


