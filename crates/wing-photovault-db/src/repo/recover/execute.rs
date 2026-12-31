use std::collections::BTreeSet;

use rusqlite::{params, Transaction, TransactionBehavior};
use wing_photovault_core::copy::find_wingpv_copy_tmp_files;

use crate::database::{Database, FileIdentity};
use crate::error::{DbError, DbResult};
use crate::model::{JournalFilter, JournalRow, JournalState};
use crate::repo::assets::bump_catalog_generation;
use crate::repo::file_ops::split_rel_path_parts;
use crate::repo::journal::transition_journal_state_in_tx;
use crate::repo::retention::ensure_path_not_reserved_by_retained;
use crate::repo::storage::{
    ensure_path_contained_in_root, validate_safe_rel_path, IdentityRequirement, StoragePolicy,
};
use crate::repo::time::now_utc_ns;

use super::diagnostics::{
    check_journal_health_scoped, collect_reference_mismatches_scoped, extract_uncleaned_tmp_markers,
};
use super::observe::{find_tmp_files, observe_entry_endpoints, parse_tmp_filename};
use super::plan::plan_entry_recovery;
use super::precheck::{
    check_copy_commit_preconditions, check_entry_still_consistent_in_tx,
    check_move_commit_preconditions, reverify_locked_commit_in_tx, EntryPrecondition,
};
use super::{
    EntityObservation, PlannedDecision, RecoverAction, RecoverEntryReport, RecoverReport,
    RecoverRequest, RetainedArtifact,
};

fn apply_finalize_move_commit(
    db: &Database,
    host_id: &str,
    identity_req: IdentityRequirement,
    row: &JournalRow,
) -> DbResult<(RecoverAction, String, String)> {
    let now = now_utc_ns()?;
    let (Some(dst_st), Some(dst_rel)) =
        (row.dst_storage_id.as_deref(), row.dst_rel_path.as_deref())
    else {
        return Ok((
            RecoverAction::Held,
            row.state.clone(),
            "missing destination storage/path for move finalization".to_string(),
        ));
    };

    let tx = Transaction::new_unchecked(&db.conn, TransactionBehavior::Immediate)?;
    let verified = match reverify_locked_commit_in_tx(
        db,
        &tx,
        host_id,
        identity_req,
        row,
        PlannedDecision::FinalizeMoveCommit,
        "move",
    )? {
        Ok(v) => v,
        Err(early) => return Ok(early),
    };
    let observed_hash = verified.observed_hash.as_str();

    let plan = match check_move_commit_preconditions(&tx, row, verified.dst_root.as_deref())? {
        Ok(p) => p,
        Err(reason) => return Ok((RecoverAction::Held, row.state.clone(), reason)),
    };

    let note = match plan.existing_dst_fid {
        Some(dst_fid) => {
            transition_journal_state_in_tx(
                &tx,
                row.id,
                JournalState::Committed,
                Some(observed_hash),
                Some("recovered: finalized verified move after source removal (merged into existing matching dst file)"),
                now,
            )?;
            tx.execute(
                "UPDATE files SET asset_id = ?1, presence = 'present', updated_at = ?2, last_seen_at = ?2, last_verified_at = ?2 WHERE id = ?3",
                params![plan.src_aid, now, dst_fid],
            )?;
            tx.execute("DELETE FROM files WHERE id = ?1", params![plan.file_id])?;
            format!("recovered verified move by merging into matching dst file #{dst_fid}")
        }
        None => {
            transition_journal_state_in_tx(
                &tx,
                row.id,
                JournalState::Committed,
                Some(observed_hash),
                Some("recovered: finalized verified move after source removal"),
                now,
            )?;
            let (file_name, file_stem, ext) = split_rel_path_parts(dst_rel);
            tx.execute(
                "UPDATE files
                 SET storage_key = ?1, rel_path = ?2, file_name = ?3, file_stem = ?4, ext = ?5,
                     presence = 'present', updated_at = ?6, last_seen_at = ?6, last_verified_at = ?6
                 WHERE id = ?7",
                params![
                    plan.dst_sk,
                    dst_rel,
                    file_name,
                    file_stem,
                    ext,
                    now,
                    plan.file_id
                ],
            )?;
            format!(
                "recovered verified move by relocating file #{} to '{dst_st}:{dst_rel}'",
                plan.file_id
            )
        }
    };

    let _ = bump_catalog_generation(&tx)?;
    tx.commit()?;
    Ok((RecoverAction::FinalizedCommitted, "committed".to_string(), note))
}

fn apply_finalize_copy_commit(
    db: &Database,
    host_id: &str,
    identity_req: IdentityRequirement,
    row: &JournalRow,
) -> DbResult<(RecoverAction, String, String)> {
    let now = now_utc_ns()?;
    let (Some(dst_st), Some(dst_rel)) =
        (row.dst_storage_id.as_deref(), row.dst_rel_path.as_deref())
    else {
        return Ok((
            RecoverAction::Held,
            row.state.clone(),
            "missing destination metadata for copy finalization".to_string(),
        ));
    };

    let tx = Transaction::new_unchecked(&db.conn, TransactionBehavior::Immediate)?;
    let verified = match reverify_locked_commit_in_tx(
        db,
        &tx,
        host_id,
        identity_req,
        row,
        PlannedDecision::FinalizeCopyCommit,
        "copy",
    )? {
        Ok(v) => v,
        Err(early) => return Ok(early),
    };
    let observed_hash = verified.observed_hash.as_str();
    let observed_size = verified.observed_size;

    let plan = match check_copy_commit_preconditions(
        &tx,
        row,
        observed_hash,
        verified.dst_root.as_deref(),
    )? {
        Ok(p) => p,
        Err(reason) => return Ok((RecoverAction::Held, row.state.clone(), reason)),
    };

    match plan.existing_dst_fid {
        Some(dst_fid) => {
            tx.execute(
                "UPDATE files
                 SET asset_id = COALESCE(?1, asset_id),
                     role = ?2,
                     presence = 'present',
                     updated_at = ?3,
                     last_seen_at = ?3,
                     last_verified_at = ?3
                 WHERE id = ?4",
                params![plan.asset_id, plan.target_role, now, dst_fid],
            )?;
        }
        None => {
            let (file_name, file_stem, ext) = split_rel_path_parts(dst_rel);
            let mtime_ns = row
                .file_id
                .and_then(|fid| {
                    tx.query_row(
                        "SELECT mtime_ns FROM files WHERE id = ?1",
                        params![fid],
                        |r| r.get::<_, i64>(0),
                    )
                    .ok()
                })
                .unwrap_or(now);
            tx.execute(
                "INSERT INTO files (
                    storage_key, rel_path, file_name, file_stem, ext, byte_size, mtime_ns,
                    content_id, asset_id, role, presence, created_at, updated_at, last_seen_at, last_verified_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'present', ?11, ?11, ?11, ?11)",
                params![
                    plan.dst_sk,
                    dst_rel,
                    file_name,
                    file_stem,
                    ext,
                    observed_size as i64,
                    mtime_ns,
                    plan.content_id,
                    plan.asset_id,
                    plan.target_role,
                    now
                ],
            )?;
        }
    }

    transition_journal_state_in_tx(
        &tx,
        row.id,
        JournalState::Committed,
        Some(observed_hash),
        Some("recovered: finalized verified copy into catalog"),
        now,
    )?;
    let _ = bump_catalog_generation(&tx)?;
    tx.commit()?;
    Ok((
        RecoverAction::FinalizedCommitted,
        "committed".to_string(),
        format!("recovered verified {} at '{dst_st}:{dst_rel}'", row.op_type),
    ))
}

fn apply_terminal_transition(
    db: &Database,
    host_id: &str,
    identity_req: IdentityRequirement,
    row: &JournalRow,
    target_state: JournalState,
    action: RecoverAction,
    reason: &str,
) -> DbResult<(RecoverAction, String, String)> {
    let now = now_utc_ns()?;
    let tx = Transaction::new_unchecked(&db.conn, TransactionBehavior::Immediate)?;
    match check_entry_still_consistent_in_tx(&tx, row)? {
        EntryPrecondition::Ready => {}
        EntryPrecondition::StateChanged(cur) => {
            return Ok((
                RecoverAction::SkippedAlreadyChanged,
                cur,
                "journal entry state changed concurrently before recovery transition".to_string(),
            ));
        }
        EntryPrecondition::RowModified(cur) => {
            return Ok((
                RecoverAction::SkippedAlreadyChanged,
                cur,
                "journal entry fields changed concurrently before recovery transition".to_string(),
            ));
        }
        EntryPrecondition::ReferenceMismatch(reason) => {
            return Ok((RecoverAction::Held, row.state.clone(), reason));
        }
    }

    // Re-observe live endpoints and DB grounds under the write lock before transitioning
    // to RollBack or ResolveSuperseded (catches dst appearing or catalog row turning missing).
    let (src_obs, src_root, dst_obs, dst_root) =
        observe_entry_endpoints(db, host_id, identity_req, row, true);
    let replanned = plan_entry_recovery(
        db,
        row,
        src_obs.as_ref(),
        src_root.as_deref(),
        dst_obs.as_ref(),
        dst_root.as_deref(),
    )?;
    let still_matches = matches!(
        (target_state, &replanned),
        (JournalState::RolledBack, PlannedDecision::RollBack { .. })
            | (
                JournalState::Resolved,
                PlannedDecision::ResolveSuperseded { .. }
            )
    );
    if !still_matches {
        return Ok((
            RecoverAction::Held,
            row.state.clone(),
            format!(
                "pre-transition re-verification changed recovery decision from {:?} to {replanned:?}; holding",
                target_state.as_str()
            ),
        ));
    }

    transition_journal_state_in_tx(&tx, row.id, target_state, None, Some(reason), now)?;
    tx.commit()?;
    Ok((action, target_state.as_str().to_string(), reason.to_string()))
}

fn collect_retained_tmp_artifacts(
    db: &Database,
    req: &RecoverRequest<'_>,
    force_missing_file_identity: bool,
    retained_artifacts: &mut Vec<RetainedArtifact>,
) -> DbResult<()> {
    // Inspect explicit owned-tmp candidates. Because `#![forbid(unsafe_code)]` prohibits
    // OS-level handle-pinned atomic unlink (e.g. Win32 SetFileInformationByHandle),
    // `recover_journal` NEVER deletes files by path here; it validates filename/catalog/
    // mount/identity and ALWAYS preserves and reports every candidate for safe review.
    for cand in req.cleanup_candidates {
        if let Err(e) = validate_safe_rel_path(&cand.rel_path) {
            retained_artifacts.push(RetainedArtifact {
                journal_id: cand.journal_id,
                storage_id: Some(cand.storage_id.clone()),
                path: cand.rel_path.clone(),
                reason: format!("unsafe rel_path; preserved ({e})"),
            });
            continue;
        }
        let file_name = cand.rel_path.rsplit('/').next().unwrap_or("");
        let is_known_tmp_name = parse_tmp_filename(file_name).is_some()
            || wing_photovault_core::copy::parse_wingpv_copy_tmp_filename(file_name).is_some();
        if !is_known_tmp_name {
            retained_artifacts.push(RetainedArtifact {
                journal_id: cand.journal_id,
                storage_id: Some(cand.storage_id.clone()),
                path: cand.rel_path.clone(),
                reason: "not a recognized WING PhotoVault temporary filename; preserved"
                    .to_string(),
            });
            continue;
        }
        if let Some(sk) = db.resolve_storage_key(&cand.storage_id)? {
            let in_files: bool = db.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM files WHERE storage_key = ?1 AND rel_path = ?2)",
                params![sk, cand.rel_path],
                |r| r.get(0),
            )?;
            let in_retained = ensure_path_not_reserved_by_retained(
                &db.conn,
                sk,
                &cand.storage_id,
                &cand.rel_path,
            )
            .is_err();
            if in_files || in_retained {
                retained_artifacts.push(RetainedArtifact {
                    journal_id: cand.journal_id,
                    storage_id: Some(cand.storage_id.clone()),
                    path: cand.rel_path.clone(),
                    reason: "path is protected by catalog (files or retained); preserved"
                        .to_string(),
                });
                continue;
            }
        }
        let assess = match db.verify_live_for_operation(
            &cand.storage_id,
            req.host_id,
            StoragePolicy::ReadSource,
            req.identity_req,
            false,
            req.dry_run,
        ) {
            Ok(a) => a,
            Err(e) => {
                retained_artifacts.push(RetainedArtifact {
                    journal_id: cand.journal_id,
                    storage_id: Some(cand.storage_id.clone()),
                    path: cand.rel_path.clone(),
                    reason: format!(
                        "storage/volume identity verification failed; preserved ({e})"
                    ),
                });
                continue;
            }
        };
        let Some(root) = assess.root_path else {
            retained_artifacts.push(RetainedArtifact {
                journal_id: cand.journal_id,
                storage_id: Some(cand.storage_id.clone()),
                path: cand.rel_path.clone(),
                reason: "missing mount root; preserved".to_string(),
            });
            continue;
        };
        let full = root.join(cand.rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
        if let Err(e) = ensure_path_contained_in_root(&root, &cand.rel_path, true) {
            retained_artifacts.push(RetainedArtifact {
                journal_id: cand.journal_id,
                storage_id: Some(cand.storage_id.clone()),
                path: full.display().to_string(),
                reason: format!("path containment check failed; preserved ({e})"),
            });
            continue;
        }
        let Some(expected_id) = cand.expected_identity.as_ref() else {
            retained_artifacts.push(RetainedArtifact {
                journal_id: cand.journal_id,
                storage_id: Some(cand.storage_id.clone()),
                path: full.display().to_string(),
                reason:
                    "expected file identity unavailable; cannot prove ownership (preserved)"
                        .to_string(),
            });
            continue;
        };
        let actual_id = if force_missing_file_identity {
            None
        } else {
            match FileIdentity::from_regular_non_reparse_path(&full) {
                Ok(id) => id,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    retained_artifacts.push(RetainedArtifact {
                        journal_id: cand.journal_id,
                        storage_id: Some(cand.storage_id.clone()),
                        path: full.display().to_string(),
                        reason: format!("failed to inspect file identity; preserved ({e})"),
                    });
                    continue;
                }
            }
        };
        if actual_id.as_ref() != Some(expected_id) {
            retained_artifacts.push(RetainedArtifact {
                journal_id: cand.journal_id,
                storage_id: Some(cand.storage_id.clone()),
                path: full.display().to_string(),
                reason:
                    "file identity mismatch or unavailable (possible tmp-name reuse); preserved"
                        .to_string(),
            });
            continue;
        }
        retained_artifacts.push(RetainedArtifact {
            journal_id: cand.journal_id,
            storage_id: Some(cand.storage_id.clone()),
            path: full.display().to_string(),
            reason: "identity verified, but atomic handle-pinned unlink is unavailable in safe Rust (#![forbid(unsafe_code)]); preserved for review".to_string(),
        });
    }

    // Report discovered stray `.wingpv-tmp-{journal_id}-{uuid}` and legacy
    // `.wingpv-copy-{pid}-{seq}.tmp` files without blindly deleting them.
    if req.scan_tmp_files {
        for cfg in db.list_storage_configs()? {
            let Ok(assess) = db.verify_live_for_operation(
                &cfg.id,
                req.host_id,
                StoragePolicy::ReadSource,
                req.identity_req,
                false,
                req.dry_run,
            ) else {
                continue;
            };
            if let Some(root) = assess.root_path {
                for (jid, path) in find_tmp_files(&root) {
                    retained_artifacts.push(RetainedArtifact {
                        journal_id: jid,
                        storage_id: Some(cfg.id.clone()),
                        path: path.display().to_string(),
                        reason:
                            "discovered leftover temporary file (.wingpv-tmp-*); preserved for review"
                                .to_string(),
                    });
                }
                for stray in find_wingpv_copy_tmp_files(&root) {
                    retained_artifacts.push(RetainedArtifact {
                        journal_id: None,
                        storage_id: Some(cfg.id.clone()),
                        path: stray.path.display().to_string(),
                        reason:
                            "discovered leftover legacy temporary file (.wingpv-copy-*); preserved for review"
                                .to_string(),
                    });
                }
            }
        }
    }

    // Also surface `uncleaned_tmp` markers from `failed` entries so operators see them.
    let failed_rows = db.list_journal_entries(&JournalFilter {
        op_type: None,
        state: Some("failed".to_string()),
        incomplete_only: false,
        limit: req.limit,
    })?;
    for row in &failed_rows {
        if let Some(err_msg) = row.error_message.as_deref() {
            for marker in extract_uncleaned_tmp_markers(err_msg) {
                retained_artifacts.push(RetainedArtifact {
                    journal_id: Some(row.id),
                    storage_id: row.dst_storage_id.clone(),
                    path: marker,
                    reason:
                        "recorded uncleaned_tmp marker on failed journal entry; preserved for review"
                            .to_string(),
                });
            }
        }
    }

    Ok(())
}

pub(super) fn recover_journal_inner(
    db: &Database,
    req: &RecoverRequest<'_>,
    before_apply_entry: Option<&dyn Fn(i64)>,
    force_missing_file_identity: bool,
) -> DbResult<RecoverReport> {
    let consistency = match req.op_group_id {
        Some(gid) => db.verify_journal_pending_consistency_for_group(gid)?,
        None => db.verify_journal_pending_consistency()?,
    };
    let reference_mismatches = collect_reference_mismatches_scoped(db, req.op_group_id)?;

    let inconsistent_ids: BTreeSet<i64> = consistency
        .only_in_history
        .iter()
        .chain(consistency.only_in_pending.iter())
        .copied()
        .collect();
    let mismatch_ids: BTreeSet<i64> = reference_mismatches.iter().map(|m| m.journal_id).collect();

    let open_rows: Vec<JournalRow> = db.list_journal_entries_for_group(
        &JournalFilter {
            op_type: None,
            state: None,
            incomplete_only: true,
            limit: req.limit,
        },
        req.op_group_id,
    )?;

    let mut entries = Vec::with_capacity(open_rows.len());
    let mut retained_artifacts = Vec::new();
    let tmp_removed_count = 0usize;

    for row in &open_rows {
        // Collect any uncleaned_tmp markers recorded on this journal entry (never deleted blindly).
        if let Some(err_msg) = row.error_message.as_deref() {
            for marker in extract_uncleaned_tmp_markers(err_msg) {
                retained_artifacts.push(RetainedArtifact {
                    journal_id: Some(row.id),
                    storage_id: row.dst_storage_id.clone(),
                    path: marker,
                    reason: "recorded uncleaned_tmp marker in journal_history; ownership cannot be re-verified without original open handle (preserved)".to_string(),
                });
            }
        }

        // NEVER hide consistency or reference mismatches by forcing terminal states.
        if inconsistent_ids.contains(&row.id) || mismatch_ids.contains(&row.id) {
            entries.push(RecoverEntryReport {
                journal_id: row.id,
                op_type: row.op_type.clone(),
                previous_state: row.state.clone(),
                resulting_state: row.state.clone(),
                action: RecoverAction::Held,
                src_observation: None,
                dst_observation: None,
                reason: "journal_history/journal_pending consistency or reference mismatch; holding without forcing terminal transition".to_string(),
            });
            continue;
        }

        let (src_obs, src_root, dst_obs, dst_root) =
            observe_entry_endpoints(db, req.host_id, req.identity_req, row, req.dry_run);

        let decision = plan_entry_recovery(
            db,
            row,
            src_obs.as_ref(),
            src_root.as_deref(),
            dst_obs.as_ref(),
            dst_root.as_deref(),
        )?;

        if let Some(hook) = before_apply_entry {
            hook(row.id);
        }

        let (action, resulting_state, reason) = match decision {
            PlannedDecision::Hold { reason } => (RecoverAction::Held, row.state.clone(), reason),
            PlannedDecision::RollBack { reason } if req.dry_run => (
                RecoverAction::RolledBack,
                "rolled_back".to_string(),
                format!("[dry-run] {reason}"),
            ),
            PlannedDecision::RollBack { reason } => apply_terminal_transition(
                db,
                req.host_id,
                req.identity_req,
                row,
                JournalState::RolledBack,
                RecoverAction::RolledBack,
                &reason,
            )?,
            PlannedDecision::ResolveSuperseded { reason } if req.dry_run => (
                RecoverAction::ResolvedSuperseded,
                "resolved".to_string(),
                format!("[dry-run] {reason}"),
            ),
            PlannedDecision::ResolveSuperseded { reason } => apply_terminal_transition(
                db,
                req.host_id,
                req.identity_req,
                row,
                JournalState::Resolved,
                RecoverAction::ResolvedSuperseded,
                &reason,
            )?,
            PlannedDecision::FinalizeMoveCommit if req.dry_run => {
                match check_move_commit_preconditions(&db.conn, row, dst_root.as_deref())? {
                    Ok(_) => (
                        RecoverAction::FinalizedCommitted,
                        "committed".to_string(),
                        "[dry-run] would finalize verified move after source removal".to_string(),
                    ),
                    Err(reason) => (
                        RecoverAction::Held,
                        row.state.clone(),
                        format!("[dry-run] {reason}"),
                    ),
                }
            }
            PlannedDecision::FinalizeMoveCommit => {
                apply_finalize_move_commit(db, req.host_id, req.identity_req, row)?
            }
            PlannedDecision::FinalizeCopyCommit if req.dry_run => {
                let Some(EntityObservation::Matched { actual_hash, .. }) = dst_obs.as_ref() else {
                    return Err(DbError::InvalidInput(
                        "internal error: FinalizeCopyCommit without matched dst".into(),
                    ));
                };
                match check_copy_commit_preconditions(
                    &db.conn,
                    row,
                    actual_hash,
                    dst_root.as_deref(),
                )? {
                    Ok(_) => (
                        RecoverAction::FinalizedCommitted,
                        "committed".to_string(),
                        format!(
                            "[dry-run] would finalize verified {} into catalog",
                            row.op_type
                        ),
                    ),
                    Err(reason) => (
                        RecoverAction::Held,
                        row.state.clone(),
                        format!("[dry-run] {reason}"),
                    ),
                }
            }
            PlannedDecision::FinalizeCopyCommit => {
                apply_finalize_copy_commit(db, req.host_id, req.identity_req, row)?
            }
        };

        entries.push(RecoverEntryReport {
            journal_id: row.id,
            op_type: row.op_type.clone(),
            previous_state: row.state.clone(),
            resulting_state,
            action,
            src_observation: src_obs,
            dst_observation: dst_obs,
            reason,
        });
    }

    collect_retained_tmp_artifacts(db, req, force_missing_file_identity, &mut retained_artifacts)?;

    let readiness_after = check_journal_health_scoped(db, req.op_group_id)?;
    Ok(RecoverReport {
        dry_run: req.dry_run,
        consistency,
        reference_mismatches,
        entries,
        retained_artifacts,
        tmp_removed_count,
        readiness_after,
    })
}
