use crate::cli::*;
use crate::common::*;
use crate::trash::box_transfer::move_file_to_hidden_box;
use crate::trash::record_selector::parse_id_spec;
use crate::trash::restore_destination::{
    build_vault_restore_dest, parse_restore_to_spec, resolve_single_restore_dest,
};
use crate::ui;
use crate::ux;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use serde::Serialize;
use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::copy::{
    safe_join_rel_path, verified_copy_file, CopyStatus,
};
use wing_photovault_core::hashing::hash_file;
use wing_photovault_core::model::{
    current_host_os, StorageTier,
};
use wing_photovault_core::platform::QUARANTINE_DIR_NAME;
use crate::storage_guard::{
    ensure_storage_online, paths_refer_to_same_file, verify_storage_volume,
};
use wing_photovault_db::{
    compile_path_regex, matches_rel_path_filter_with_regex, Database,
    DuplicateFilter, JournalEntryInput, JournalOpType, JournalState, QuarantineRecordInput,
    RestoreCommitMode,
};

pub(crate) struct QuarantineOpts<'a> {
    pub(crate) list_only: bool,
    pub(crate) duplicates: bool,
    pub(crate) to_dir: Option<&'a Path>,
    pub(crate) storage_id: Option<String>,
    pub(crate) path_prefix: Option<String>,
    pub(crate) path_contains: Option<String>,
    pub(crate) path_regex: Option<String>,
    pub(crate) min_bytes: u64,
    pub(crate) limit: Option<usize>,
    pub(crate) dry_run: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct QuarantineItemResult {
    pub(crate) file_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) quarantine_record_id: Option<i64>,
    pub(crate) storage_id: String,
    pub(crate) rel_path: String,
    pub(crate) quarantine_path: String,
    pub(crate) byte_size: u64,
    pub(crate) status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct QuarantineReport {
    pub(crate) dry_run: bool,
    pub(crate) quarantine_root: String,
    pub(crate) quarantined: u64,
    pub(crate) would_quarantine: u64,
    pub(crate) skipped_unsafe: u64,
    pub(crate) errors: u64,
    pub(crate) bytes_reclaimed: u64,
    pub(crate) items: Vec<QuarantineItemResult>,
}


/// Fast on-disk preflight for `--dry-run`: checks existence, regular non-symlink file, and exact byte size
/// without reading file contents. Non-dry-run execution always performs full cryptographic hash verification.
fn verify_file_metadata_fast(path: &Path, expected_size: u64) -> std::io::Result<bool> {
    let meta = std::fs::symlink_metadata(path)?;
    Ok(meta.is_file() && !meta.file_type().is_symlink() && meta.len() == expected_size)
}

pub(crate) fn cmd_quarantine(
    config_path: &Path,
    opts: QuarantineOpts<'_>,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    if opts.list_only {
        let db = Database::open_read_only(&cfg.general.db_path)?;
        let rows = db.list_quarantine_records(true, opts.limit)?;
        match format {
            OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&rows)?),
            OutputFormat::Jsonl => {
                for r in &rows {
                    println!("{}", serde_json::to_string(r)?);
                }
            }
            OutputFormat::Text => {
                let mut pager = ui::Pager::new();
                if rows.is_empty() {
                    pager.line("No active quarantined files.")?;
                } else {
                    pager.line(ui::header(&format!(
                        "Active Quarantined Files ({}):",
                        rows.len()
                    )))?;
                    for r in &rows {
                        let asset_disp = r
                            .asset_id
                            .map(|id| format!("#{id}"))
                            .unwrap_or_else(|| "-".to_string());
                        if !pager.line(format!(
                            "  - {} {}",
                            ui::accent(&format!("#{}", r.id)),
                            ui::badge(&r.reason),
                        ))? {
                            break;
                        }
                        if !pager.line(format!(
                            "      {} {}",
                            ui::path(&fmt_vault_path(&r.orig_storage_id, &r.orig_rel_path)),
                            ui::dim(&format!(
                                "({}, asset={})",
                                human_bytes(r.byte_size.max(0) as u64),
                                asset_disp
                            ))
                        ))? {
                            break;
                        }
                        if !pager.line(ui::dim(&format!("      -> {}", r.quarantine_path)))? {
                            break;
                        }
                    }
                }
            }
        }
        return Ok(());
    }

    if !opts.duplicates {
        anyhow::bail!("specify either `--duplicates` to quarantine redundant duplicates or `--list` to inspect quarantined files");
    }

    // Resolve quarantine destination root: explicit `--to`, configured `tier = "quarantine"` storage,
    // or `None` to fall back to per-storage hidden `<storage_root>/.wing-photovault-quarantine/` (O(1) rename).
    let explicit_q_root: Option<PathBuf> = if let Some(dir) = opts.to_dir {
        Some(dir.to_path_buf())
    } else {
        cfg.storages
            .iter()
            .find(|s| s.tier == StorageTier::Quarantine && s.allows_mutation())
            .map(|qs| qs.root.clone())
    };
    let report_q_root = explicit_q_root
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| format!("<storage_root>/{QUARANTINE_DIR_NAME}"));

    let mut db = if opts.dry_run {
        Database::open_read_only(&cfg.general.db_path)?
    } else {
        let db = Database::open(&cfg.general.db_path)?;
        db.upsert_host(&cfg.host.id, &cfg.host.name, current_host_os())?;
        db
    };

    let storage_map: std::collections::HashMap<&str, &StorageConfig> = cfg
        .storages
        .iter()
        .map(|s| (s.id.as_str(), s))
        .collect();

    let compiled_path_regex = opts
        .path_regex
        .as_deref()
        .map(compile_path_regex)
        .transpose()?;

    let sp = start_spinner(quiet, "重複ファイルグループを集計中...");
    let dup_report = db.find_duplicates(&DuplicateFilter {
        storage_id: opts.storage_id,
        path_prefix: opts.path_prefix.clone(),
        path_contains: opts.path_contains.clone(),
        path_regex: opts.path_regex.clone(),
        include_backups: false,
        include_sidecars: false,
        min_bytes: opts.min_bytes,
        limit: opts.limit,
    });
    sp.finish_and_clear();
    let dup_report = dup_report?;

    let op_group_id = format!("quarantine-{}", chrono::Utc::now().timestamp_millis());
    let mut report = QuarantineReport {
        dry_run: opts.dry_run,
        quarantine_root: report_q_root,
        quarantined: 0,
        would_quarantine: 0,
        skipped_unsafe: 0,
        errors: 0,
        bytes_reclaimed: 0,
        items: Vec::new(),
    };

    // Cache per-storage volume identity & availability checks (avoids repeated OS/DB calls per file).
    let mut storage_volume_ok: HashMap<String, bool> = HashMap::new();
    let mut check_storage_volume = |db: &Database, st: &StorageConfig| -> bool {
        if let Some(&ok) = storage_volume_ok.get(&st.id) {
            return ok;
        }
        let ok = ensure_storage_online(st, "storage")
            .and_then(|_| verify_storage_volume(db, st, "storage"))
            .is_ok();
        storage_volume_ok.insert(st.id.clone(), ok);
        ok
    };

    let pb = if quiet || dup_report.groups.is_empty() {
        ProgressBar::hidden()
    } else {
        let bar = ProgressBar::with_draw_target(
            Some(dup_report.groups.len() as u64),
            ProgressDrawTarget::stderr(),
        );
        bar.set_style(
            ProgressStyle::with_template(
                "{spinner:.cyan} {msg} [{pos}/{len}] ({elapsed_precise})",
            )
            .unwrap_or_else(|_| ProgressStyle::default_bar()),
        );
        bar.set_message(if opts.dry_run {
            "隔離対象を検証中 (dry-run)..."
        } else {
            "重複ファイルを検証・隔離中..."
        });
        bar.enable_steady_tick(std::time::Duration::from_millis(120));
        bar
    };

    for group in &dup_report.groups {
        pb.inc(1);
        if group.actionable_copies < 2 {
            continue;
        }

        // Filter target duplicates BEFORE verifying `keep_row` so groups with no matching duplicates
        // never incur unnecessary disk/hash I/O on the keep copy.
        let matching_dups: Vec<_> = group
            .files
            .iter()
            .filter(|f| {
                f.recommendation == "duplicate"
                    && matches_rel_path_filter_with_regex(
                        &f.rel_path,
                        opts.path_prefix.as_deref(),
                        opts.path_contains.as_deref(),
                        compiled_path_regex.as_ref(),
                    )
            })
            .collect();
        if matching_dups.is_empty() {
            continue;
        }

        let algo = parse_hash_algo_str(&group.hash_algo);
        let expected_size = group.byte_size.max(0) as u64;

        // Fail Closed: verify that the designated "keep" copy is physically present (and matches hash
        // on real execution; fast metadata/size check on `--dry-run` to avoid reading GBs from HDD).
        let Some(keep_row) = group.files.iter().find(|f| f.recommendation == "keep") else {
            report.skipped_unsafe += matching_dups.len() as u64;
            continue;
        };
        let keep_verified = storage_map
            .get(keep_row.storage_id.as_str())
            .and_then(|st| {
                if !check_storage_volume(&db, st) {
                    return None;
                }
                let abs = safe_join_rel_path(&st.root, &keep_row.rel_path, false).ok()?;
                if opts.dry_run {
                    verify_file_metadata_fast(&abs, expected_size).ok()
                } else {
                    let h = hash_file(&abs, algo, false).ok()?;
                    Some(h.hash_hex.eq_ignore_ascii_case(&group.hash_hex))
                }
            })
            .unwrap_or(false);

        if !keep_verified {
            report.skipped_unsafe += matching_dups.len() as u64;
            for f in &matching_dups {
                report.items.push(QuarantineItemResult {
                    file_id: f.file_id,
                    quarantine_record_id: None,
                    storage_id: f.storage_id.clone(),
                    rel_path: f.rel_path.clone(),
                    quarantine_path: String::new(),
                    byte_size: expected_size,
                    status: "skipped_unsafe".into(),
                    detail: Some(format!(
                        "keep copy '{}:{}' could not be verified on disk (Fail Closed)",
                        keep_row.storage_id, keep_row.rel_path
                    )),
                });
            }
            continue;
        }

        for dup in matching_dups {
            let Some(st) = storage_map.get(dup.storage_id.as_str()) else {
                report.skipped_unsafe += 1;
                continue;
            };
            // Double-check core invariant: NEVER quarantine read_only, backup, or external storages
            if !st.allows_duplicate_quarantine() || !check_storage_volume(&db, st) {
                report.skipped_unsafe += 1;
                continue;
            }

            let src_abs = match safe_join_rel_path(&st.root, &dup.rel_path, false) {
                Ok(p) => p,
                Err(err) => {
                    report.errors += 1;
                    report.items.push(QuarantineItemResult {
                        file_id: dup.file_id,
                        quarantine_record_id: None,
                        storage_id: dup.storage_id.clone(),
                        rel_path: dup.rel_path.clone(),
                        quarantine_path: String::new(),
                        byte_size: expected_size,
                        status: "error".into(),
                        detail: Some(err),
                    });
                    continue;
                }
            };
            let (item_q_root, q_rel, use_same_volume_rename) = match explicit_q_root.as_ref() {
                Some(qr) => (qr.clone(), format!("{}/{}", dup.storage_id, dup.rel_path), false),
                None => (
                    st.root.join(QUARANTINE_DIR_NAME),
                    dup.rel_path.clone(),
                    true,
                ),
            };
            let q_abs = match safe_join_rel_path(&item_q_root, &q_rel, false) {
                Ok(p) => p,
                Err(err) => {
                    report.errors += 1;
                    report.items.push(QuarantineItemResult {
                        file_id: dup.file_id,
                        quarantine_record_id: None,
                        storage_id: dup.storage_id.clone(),
                        rel_path: dup.rel_path.clone(),
                        quarantine_path: String::new(),
                        byte_size: expected_size,
                        status: "error".into(),
                        detail: Some(err),
                    });
                    continue;
                }
            };
            let q_abs_str = q_abs.to_string_lossy().into_owned();

            // TOCTOU guard: on real execution, re-hash source on disk before touching anything;
            // on `--dry-run`, verify on-disk metadata/size without reading the entire file.
            if opts.dry_run {
                match verify_file_metadata_fast(&src_abs, expected_size) {
                    Ok(true) => {}
                    Ok(false) => {
                        report.skipped_unsafe += 1;
                        report.items.push(QuarantineItemResult {
                            file_id: dup.file_id,
                            quarantine_record_id: None,
                            storage_id: dup.storage_id.clone(),
                            rel_path: dup.rel_path.clone(),
                            quarantine_path: q_abs_str,
                            byte_size: expected_size,
                            status: "skipped_unsafe".into(),
                            detail: Some(
                                "source metadata/size changed on disk since last scan (Fail Closed)"
                                    .into(),
                            ),
                        });
                        continue;
                    }
                    Err(err) => {
                        report.errors += 1;
                        report.items.push(QuarantineItemResult {
                            file_id: dup.file_id,
                            quarantine_record_id: None,
                            storage_id: dup.storage_id.clone(),
                            rel_path: dup.rel_path.clone(),
                            quarantine_path: q_abs_str,
                            byte_size: expected_size,
                            status: "error".into(),
                            detail: Some(err.to_string()),
                        });
                        continue;
                    }
                }
            } else {
                match hash_file(&src_abs, algo, false) {
                    Ok(h) if h.hash_hex.eq_ignore_ascii_case(&group.hash_hex) => {}
                    Ok(_) => {
                        report.skipped_unsafe += 1;
                        report.items.push(QuarantineItemResult {
                            file_id: dup.file_id,
                            quarantine_record_id: None,
                            storage_id: dup.storage_id.clone(),
                            rel_path: dup.rel_path.clone(),
                            quarantine_path: q_abs_str,
                            byte_size: expected_size,
                            status: "skipped_unsafe".into(),
                            detail: Some(
                                "source hash changed on disk since last scan (Fail Closed)".into(),
                            ),
                        });
                        continue;
                    }
                    Err(err) => {
                        report.errors += 1;
                        report.items.push(QuarantineItemResult {
                            file_id: dup.file_id,
                            quarantine_record_id: None,
                            storage_id: dup.storage_id.clone(),
                            rel_path: dup.rel_path.clone(),
                            quarantine_path: q_abs_str,
                            byte_size: expected_size,
                            status: "error".into(),
                            detail: Some(err.to_string()),
                        });
                        continue;
                    }
                }
            }

            let journal_id = if !opts.dry_run {
                Some(db.insert_journal_entry(&JournalEntryInput {
                    op_group_id: op_group_id.clone(),
                    op_type: JournalOpType::Quarantine,
                    state: JournalState::Planned,
                    host_id: Some(cfg.host.id.clone()),
                    asset_id: dup.asset_id,
                    file_id: Some(dup.file_id),
                    src_storage_id: Some(dup.storage_id.clone()),
                    src_rel_path: Some(dup.rel_path.clone()),
                    dst_storage_id: None,
                    dst_rel_path: Some(q_abs_str.clone()),
                    expected_algo: Some(group.hash_algo.clone()),
                    expected_hash: Some(group.hash_hex.clone()),
                    actual_hash: None,
                    byte_size: Some(group.byte_size),
                    error_message: None,
                })?)
            } else {
                None
            };

            let move_status = if use_same_volume_rename {
                if opts.dry_run {
                    Ok(CopyStatus::WouldCopy)
                } else {
                    match move_file_to_hidden_box(
                        &src_abs,
                        &q_abs,
                        algo,
                        &group.hash_hex,
                        false,
                    ) {
                        Ok(()) => Ok(CopyStatus::Copied),
                        Err(err) => Err(err.to_string()),
                    }
                }
            } else {
                let copy_res = verified_copy_file(
                    &src_abs,
                    &q_abs,
                    algo,
                    Some(&group.hash_hex),
                    opts.dry_run,
                );
                match copy_res.status {
                    CopyStatus::WouldCopy => Ok(CopyStatus::WouldCopy),
                    CopyStatus::Copied | CopyStatus::SkippedIdentical => Ok(copy_res.status),
                    CopyStatus::ConflictDifferentContent
                    | CopyStatus::MissingSource
                    | CopyStatus::Failed => Err(copy_res
                        .detail
                        .unwrap_or_else(|| "quarantine copy failed".to_string())),
                }
            };

            match move_status {
                Ok(CopyStatus::WouldCopy) => {
                    report.would_quarantine += 1;
                    report.bytes_reclaimed += group.byte_size.max(0) as u64;
                    report.items.push(QuarantineItemResult {
                        file_id: dup.file_id,
                        quarantine_record_id: None,
                        storage_id: dup.storage_id.clone(),
                        rel_path: dup.rel_path.clone(),
                        quarantine_path: q_abs_str,
                        byte_size: group.byte_size.max(0) as u64,
                        status: "would_quarantine".into(),
                        detail: None,
                    });
                }
                Ok(CopyStatus::Copied | CopyStatus::SkippedIdentical) => {
                    if let Some(jid) = journal_id {
                        db.update_journal_state(jid, JournalState::Verified, Some(&group.hash_hex), None)?;
                    }
                    let qrec_id = db.commit_quarantine_record(&QuarantineRecordInput {
                        file_id: dup.file_id,
                        asset_id: dup.asset_id,
                        content_id: group.content_id,
                        orig_storage_id: dup.storage_id.clone(),
                        orig_rel_path: dup.rel_path.clone(),
                        orig_role: dup.role.clone(),
                        quarantine_path: q_abs_str.clone(),
                        hash_algo: group.hash_algo.clone(),
                        hash_hex: group.hash_hex.clone(),
                        byte_size: group.byte_size,
                        reason: "duplicate".to_string(),
                    })?;
                    // When we copied across volumes, remove source ONLY AFTER destination is written, flushed, verified, and DB-recorded.
                    if !use_same_volume_rename {
                        if let Err(err) = std::fs::remove_file(&src_abs) {
                            if let Some(jid) = journal_id {
                                db.update_journal_state(
                                    jid,
                                    JournalState::Failed,
                                    Some(&group.hash_hex),
                                    Some(&format!("quarantine copy succeeded but remove_file failed: {err}")),
                                )?;
                            }
                            report.errors += 1;
                            report.items.push(QuarantineItemResult {
                                file_id: dup.file_id,
                                quarantine_record_id: Some(qrec_id),
                                storage_id: dup.storage_id.clone(),
                                rel_path: dup.rel_path.clone(),
                                quarantine_path: q_abs_str,
                                byte_size: group.byte_size.max(0) as u64,
                                status: "error".into(),
                                detail: Some(format!("remove_file failed: {err}")),
                            });
                            continue;
                        }
                    }
                    if let Some(jid) = journal_id {
                        db.update_journal_state(jid, JournalState::Committed, Some(&group.hash_hex), None)?;
                    }
                    report.quarantined += 1;
                    report.bytes_reclaimed += group.byte_size.max(0) as u64;
                    report.items.push(QuarantineItemResult {
                        file_id: dup.file_id,
                        quarantine_record_id: Some(qrec_id),
                        storage_id: dup.storage_id.clone(),
                        rel_path: dup.rel_path.clone(),
                        quarantine_path: q_abs_str,
                        byte_size: group.byte_size.max(0) as u64,
                        status: "quarantined".into(),
                        detail: None,
                    });
                }
                Ok(_) | Err(_) => {
                    let detail = move_status.err();
                    if let Some(jid) = journal_id {
                        db.update_journal_state(jid, JournalState::Failed, None, detail.as_deref())?;
                    }
                    report.errors += 1;
                    report.items.push(QuarantineItemResult {
                        file_id: dup.file_id,
                        quarantine_record_id: None,
                        storage_id: dup.storage_id.clone(),
                        rel_path: dup.rel_path.clone(),
                        quarantine_path: q_abs_str,
                        byte_size: group.byte_size.max(0) as u64,
                        status: "error".into(),
                        detail,
                    });
                }
            }
        }
    }
    pb.finish_and_clear();

    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        OutputFormat::Jsonl => {
            for item in &report.items {
                println!("{}", serde_json::to_string(item)?);
            }
        }
        OutputFormat::Text => {
            let mut pager = ui::Pager::new();
            let prefix = if report.dry_run {
                format!("{} ", ui::badge("dry-run"))
            } else {
                String::new()
            };
            pager.line(format!(
                "{prefix}{}  (reclaimable: {})",
                ui::header("Quarantine"),
                ui::accent(&human_bytes(report.bytes_reclaimed))
            ))?;
            pager.line(ui::dim(&format!(
                "  root: {}",
                report.quarantine_root
            )))?;
            pager.line(ui::dim(&format!(
                "  quarantined={}  would_quarantine={}  skipped_unsafe={}  errors={}",
                report.quarantined,
                report.would_quarantine,
                report.skipped_unsafe,
                report.errors,
            )))?;
            for item in &report.items {
                let qid = item
                    .quarantine_record_id
                    .map(|i| format!(" {}", ui::accent(&format!("(q#{i})"))))
                    .unwrap_or_default();
                if !pager.line(format!(
                    "  - {} {}{}",
                    ui::badge_padded(&item.status, 16),
                    ui::path(&fmt_vault_path(&item.storage_id, &item.rel_path)),
                    qid
                ))? {
                    break;
                }
                if !item.quarantine_path.is_empty()
                    && !pager.line(ui::dim(&format!("      -> {}", item.quarantine_path)))?
                {
                    break;
                }
                if let Some(detail) = item.detail.as_deref() {
                    if !pager.line(ui::dim(&format!("      — {detail}")))? {
                        break;
                    }
                }
            }
        }
    }

    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct RestoreItemResult {
    pub(crate) quarantine_record_id: i64,
    pub(crate) file_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) asset_id: Option<i64>,
    pub(crate) orig_storage_id: String,
    pub(crate) orig_rel_path: String,
    pub(crate) status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct RestoreReport {
    pub(crate) dry_run: bool,
    pub(crate) restored: u64,
    pub(crate) would_restore: u64,
    pub(crate) errors: u64,
    pub(crate) items: Vec<RestoreItemResult>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn cmd_restore(
    config_path: &Path,
    spec: Option<&str>,
    all: bool,
    to_dest: Option<&str>,
    rename_on_conflict: bool,
    dry_run: bool,
    yes: bool,
    format: OutputFormat,
) -> Result<()> {
    if spec.is_none() && !all {
        anyhow::bail!("specify quarantine record ID(s) (`--restore <SPEC>`, e.g. `12` or `1-5,10`) or `--restore-all`");
    }
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let parsed_to = to_dest
        .map(|raw| parse_restore_to_spec(raw, &cfg))
        .transpose()?;

    let mut db = if dry_run {
        Database::open_read_only(&cfg.general.db_path)?
    } else {
        let db = Database::open(&cfg.general.db_path)?;
        db.upsert_host(&cfg.host.id, &cfg.host.name, current_host_os())?;
        db
    };

    let targets = if all {
        db.list_quarantine_records(true, None)?
    } else {
        let ids = parse_id_spec(spec.unwrap())?;
        let mut selected = Vec::with_capacity(ids.len());
        for rid in ids {
            match db.get_quarantine_record(rid)? {
                Some(r) if r.status == "quarantined" => selected.push(r),
                Some(r) => anyhow::bail!("quarantine record #{rid} is already '{}'", r.status),
                None => anyhow::bail!("quarantine record #{rid} not found"),
            }
        }
        selected
    };

    if !dry_run && !yes && !targets.is_empty() && matches!(format, OutputFormat::Text) {
        let total_bytes: u64 = targets.iter().map(|r| r.byte_size.max(0) as u64).sum();
        let prompt = match to_dest {
            Some(dest) => format!(
                "隔離中のファイル {} 件（{}）を指定先 `{dest}` へ復元しますか？",
                targets.len(),
                human_bytes(total_bytes)
            ),
            None => format!(
                "隔離中のファイル {} 件（{}）を元の場所へ復元しますか？",
                targets.len(),
                human_bytes(total_bytes)
            ),
        };
        if !ux::confirm_yes_no(&prompt)? {
            println!("復元をキャンセルしました。");
            return Ok(());
        }
    }

    let storage_map: std::collections::HashMap<&str, &StorageConfig> = cfg
        .storages
        .iter()
        .map(|s| (s.id.as_str(), s))
        .collect();
    let multi_target = all || targets.len() > 1;
    let multi_storage = targets
        .iter()
        .map(|r| r.orig_storage_id.as_str())
        .collect::<HashSet<_>>()
        .len()
        > 1;
    let mut reserved_paths: HashSet<PathBuf> = HashSet::new();
    let op_group_id = format!("restore-{}", chrono::Utc::now().timestamp_millis());
    let mut report = RestoreReport {
        dry_run,
        restored: 0,
        would_restore: 0,
        errors: 0,
        items: Vec::new(),
    };

    for rec in targets {
        let resolved = match resolve_single_restore_dest(
            &db,
            &storage_map,
            &rec.orig_storage_id,
            &rec.orig_rel_path,
            parsed_to.as_ref(),
            multi_target,
            multi_storage,
            rename_on_conflict,
            &mut reserved_paths,
        ) {
            Ok(r) => r,
            Err(err) => {
                report.errors += 1;
                report.items.push(RestoreItemResult {
                    quarantine_record_id: rec.id,
                    file_id: rec.file_id,
                    asset_id: rec.asset_id,
                    orig_storage_id: rec.orig_storage_id,
                    orig_rel_path: rec.orig_rel_path,
                    status: "error".into(),
                    detail: Some(err.to_string()),
                });
                continue;
            }
        };

        let q_path = PathBuf::from(&rec.quarantine_path);
        if paths_refer_to_same_file(&q_path, &resolved.abs_path) {
            report.errors += 1;
            report.items.push(RestoreItemResult {
                quarantine_record_id: rec.id,
                file_id: rec.file_id,
                asset_id: rec.asset_id,
                orig_storage_id: rec.orig_storage_id,
                orig_rel_path: rec.orig_rel_path,
                status: "error".into(),
                detail: Some(format!(
                    "refusing to restore quarantined file onto itself ({}; Fail Closed)",
                    resolved.abs_path.display()
                )),
            });
            continue;
        }
        let algo = parse_hash_algo_str(&rec.hash_algo);
        let dest_detail = if resolved.is_alternate_dest {
            let mut note = format!("-> {}", resolved.display_label());
            if resolved.vault_target.is_none() {
                note.push_str(" (external)");
            }
            if resolved.conflict_renamed {
                note.push_str(" (renamed on conflict)");
            }
            Some(note)
        } else {
            None
        };

        if dry_run {
            let copy_res =
                verified_copy_file(&q_path, &resolved.abs_path, algo, Some(&rec.hash_hex), true);
            match copy_res.status {
                CopyStatus::WouldCopy | CopyStatus::SkippedIdentical => {
                    report.would_restore += 1;
                    report.items.push(RestoreItemResult {
                        quarantine_record_id: rec.id,
                        file_id: rec.file_id,
                        asset_id: rec.asset_id,
                        orig_storage_id: rec.orig_storage_id,
                        orig_rel_path: rec.orig_rel_path,
                        status: "would_restore".into(),
                        detail: dest_detail,
                    });
                }
                CopyStatus::ConflictDifferentContent
                | CopyStatus::MissingSource
                | CopyStatus::Failed
                | CopyStatus::Copied => {
                    report.errors += 1;
                    report.items.push(RestoreItemResult {
                        quarantine_record_id: rec.id,
                        file_id: rec.file_id,
                        asset_id: rec.asset_id,
                        orig_storage_id: rec.orig_storage_id,
                        orig_rel_path: rec.orig_rel_path,
                        status: "error".into(),
                        detail: copy_res.detail,
                    });
                }
            }
            continue;
        }

        let (dst_storage_id, dst_rel_path) = match &resolved.vault_target {
            Some((st_id, rel)) => (Some(st_id.clone()), Some(rel.clone())),
            None => (None, Some(resolved.abs_path.to_string_lossy().into_owned())),
        };
        let journal_id = Some(db.insert_journal_entry(&JournalEntryInput {
            op_group_id: op_group_id.clone(),
            op_type: JournalOpType::Restore,
            state: JournalState::Planned,
            host_id: Some(cfg.host.id.clone()),
            asset_id: rec.asset_id,
            file_id: Some(rec.file_id),
            src_storage_id: None,
            src_rel_path: Some(rec.quarantine_path.clone()),
            dst_storage_id,
            dst_rel_path,
            expected_algo: Some(rec.hash_algo.clone()),
            expected_hash: Some(rec.hash_hex.clone()),
            actual_hash: None,
            byte_size: Some(rec.byte_size),
            error_message: None,
        })?);

        let copy_res =
            verified_copy_file(&q_path, &resolved.abs_path, algo, Some(&rec.hash_hex), false);
        match copy_res.status {
            CopyStatus::Copied | CopyStatus::SkippedIdentical => {
                // Double-check safety invariant before removing quarantined source:
                // destination MUST be a distinct existing file on disk.
                if paths_refer_to_same_file(&q_path, &resolved.abs_path)
                    || !resolved.abs_path.is_file()
                {
                    let msg = "refusing to remove quarantined source: destination is not a distinct verified file (Fail Closed)".to_string();
                    if let Some(jid) = journal_id {
                        db.update_journal_state(jid, JournalState::Failed, None, Some(&msg))?;
                    }
                    report.errors += 1;
                    report.items.push(RestoreItemResult {
                        quarantine_record_id: rec.id,
                        file_id: rec.file_id,
                        asset_id: rec.asset_id,
                        orig_storage_id: rec.orig_storage_id,
                        orig_rel_path: rec.orig_rel_path,
                        status: "error".into(),
                        detail: Some(msg),
                    });
                    continue;
                }
                if let Some(jid) = journal_id {
                    db.update_journal_state(jid, JournalState::Verified, Some(&rec.hash_hex), None)?;
                }
                let commit_mode = if !resolved.is_alternate_dest {
                    RestoreCommitMode::Original
                } else if let Some((dst_st, dst_rel)) = &resolved.vault_target {
                    RestoreCommitMode::VaultPath(build_vault_restore_dest(
                        dst_st,
                        dst_rel,
                        &resolved.abs_path,
                        rec.byte_size,
                    ))
                } else {
                    RestoreCommitMode::External
                };
                let restored_fid =
                    db.commit_quarantine_restore_ex(rec.id, &commit_mode, journal_id)?;
                let _ = std::fs::remove_file(&q_path);
                report.restored += 1;
                report.items.push(RestoreItemResult {
                    quarantine_record_id: rec.id,
                    file_id: restored_fid.unwrap_or(rec.file_id),
                    asset_id: rec.asset_id,
                    orig_storage_id: rec.orig_storage_id,
                    orig_rel_path: rec.orig_rel_path,
                    status: "restored".into(),
                    detail: dest_detail,
                });
            }
            CopyStatus::ConflictDifferentContent
            | CopyStatus::MissingSource
            | CopyStatus::Failed
            | CopyStatus::WouldCopy => {
                if let Some(jid) = journal_id {
                    db.update_journal_state(jid, JournalState::Failed, None, copy_res.detail.as_deref())?;
                }
                report.errors += 1;
                report.items.push(RestoreItemResult {
                    quarantine_record_id: rec.id,
                    file_id: rec.file_id,
                    asset_id: rec.asset_id,
                    orig_storage_id: rec.orig_storage_id,
                    orig_rel_path: rec.orig_rel_path,
                    status: "error".into(),
                    detail: copy_res.detail,
                });
            }
        }
    }

    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        OutputFormat::Jsonl => {
            for item in &report.items {
                println!("{}", serde_json::to_string(item)?);
            }
        }
        OutputFormat::Text => {
            let mut pager = ui::Pager::new();
            let prefix = if report.dry_run {
                format!("{} ", ui::badge("dry-run"))
            } else {
                String::new()
            };
            pager.line(format!(
                "{prefix}{}: restored={}  would_restore={}  errors={}",
                ui::header("Restore"),
                report.restored,
                report.would_restore,
                report.errors
            ))?;
            for item in &report.items {
                let asset_disp = item
                    .asset_id
                    .map(|id| format!("#{id}"))
                    .unwrap_or_else(|| "-".to_string());
                if !pager.line(format!(
                    "  - {} {} -> {} {}",
                    ui::badge_padded(&item.status, 13),
                    ui::accent(&format!("q#{}", item.quarantine_record_id)),
                    ui::path(&fmt_vault_path(&item.orig_storage_id, &item.orig_rel_path)),
                    ui::dim(&format!("(asset={asset_disp})"))
                ))? {
                    break;
                }
                if let Some(detail) = item.detail.as_deref() {
                    if !pager.line(ui::dim(&format!("      — {detail}")))? {
                        break;
                    }
                }
            }
        }
    }

    if !report.dry_run && report.errors > 0 {
        anyhow::bail!(
            "quarantine restore finished with {} error(s) (see report above)",
            report.errors
        );
    }

    Ok(())
}


