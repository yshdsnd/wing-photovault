use std::fs;
use std::path::Path;

use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};

use super::guards::{
    ensure_held_path_not_shadowed_by_live_file, ensure_no_pending_journal_for_path,
    find_case_insensitive_file_collision, find_retained_reservation,
    verify_content_matches_history_in_tx,
};
use super::history::{
    close_retention_event_in_tx, encode_d9_recovery_meta,
    record_d9_commit_error_preserving_verified_pending, resolve_current_asset_for_content,
};
use super::types::{
    ActiveRetentionRow, CatalogDestPlan, RestoreConflictChoice, RestoreConflictReason,
    RestoreRetainedOutcome, RestoreRetainedRequest, RetentionEntityStatus, RetentionKind,
    RetentionOutcome,
};
use super::RetentionTestHooks;
use crate::error::{DbError, DbResult};
use crate::model::{JournalEntryInput, JournalOpType, JournalState};
use crate::repo::assets::bump_catalog_generation;
use crate::repo::file_ops::{
    check_free_space, hash_file_with_algo, is_same_physical_file, make_owned_tmp_name,
    make_tmp_rel_path, publish_tmp_exclusively, split_rel_path_parts, stream_copy_to_tmp,
    ExpectedMount, OwnedTmpFile, PublishOutcome,
};
use crate::repo::journal::{
    commit_journal_in_tx, ensure_journal_verified_pending_in_tx,
};
use crate::repo::metadata::recompute_asset_metadata_in_tx;
use crate::repo::storage::{
    ensure_path_contained_in_root, require_storage_key, validate_safe_rel_path, StoragePolicy,
};
use crate::repo::time::now_utc_ns;
use crate::Database;

impl Database {
    /// Inspect destination conflicts (both catalog and disk) for restoring `active` into
    /// `(dst_sk, dst_root, dst_rel_path)`.
    ///
    /// Returns `Ok(CatalogDestPlan)` if completely conflict-free, or `Err(reasons)` listing every
    /// detected conflict so the caller can present them and require an explicit choice.
    #[allow(clippy::too_many_arguments)]
    fn inspect_restore_destination_conflicts(
        conn: &rusqlite::Connection,
        active: &ActiveRetentionRow,
        is_original_target: bool,
        held_path: &Path,
        dst_sk: i64,
        dst_root: &Path,
        dst_rel_path: &str,
    ) -> DbResult<Result<CatalogDestPlan, Vec<RestoreConflictReason>>> {
        let mut reasons = Vec::new();
        let dst_path = ensure_path_contained_in_root(dst_root, dst_rel_path, false)?;

        // 1. Same physical file as held entity (hard link / case alias / storage alias).
        if is_same_physical_file(held_path, &dst_path)? {
            reasons.push(RestoreConflictReason::SamePhysicalFileAsHeld);
        }

        // 1b. Active `retained` reservation check on the destination storage (including unobserved
        //     or missing held paths of OTHER events, Unicode case-insensitively).
        if let Some((ev_id, reserved_held)) =
            find_retained_reservation(conn, dst_sk, dst_rel_path)?
        {
            reasons.push(RestoreConflictReason::RetainedPathReserved {
                event_id: ev_id,
                held_path: reserved_held,
            });
        }

        // 2. Case-insensitive path collision in catalog on the same storage (Unicode-aware).
        if let Some(existing_path) =
            find_case_insensitive_file_collision(conn, dst_sk, dst_rel_path)?
        {
            reasons.push(RestoreConflictReason::CaseInsensitivePathCollision { existing_path });
        }

        // 3. Exact disk existence check (NEVER auto-overwrite, even for identical content!).
        if dst_path.try_exists()? && !reasons.contains(&RestoreConflictReason::SamePhysicalFileAsHeld) {
            let (dst_sz, dst_hash) = hash_file_with_algo(&dst_path, active.hash_algo)?;
            if dst_sz == active.bytes && dst_hash == active.hash_hex {
                reasons.push(RestoreConflictReason::DiskSameContentDistinctFile);
            } else {
                reasons.push(RestoreConflictReason::DiskDifferingContent {
                    actual_size: dst_sz,
                    actual_hash: dst_hash,
                });
            }
        }

        // 4. Exact catalog `(dst_sk, dst_rel_path)` check (B7 `restore_plan` rules).
        let cat_row: Option<(i64, Option<i64>, String, String)> = conn
            .query_row(
                "SELECT id, content_id, presence, role
                 FROM files
                 WHERE storage_key = ?1 AND rel_path = ?2",
                params![dst_sk, dst_rel_path],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;

        let plan = match cat_row {
            None => CatalogDestPlan::Unregistered,
            Some((fid, cid_opt, presence, role)) => {
                let is_matching_placeholder = is_original_target
                    && Some(fid) == active.source_file
                    && cid_opt == Some(active.content_id)
                    && presence == "missing"
                    && role == active.kind.placeholder_file_role();
                if is_matching_placeholder {
                    CatalogDestPlan::Placeholder { file_id: fid }
                } else if !dst_path.try_exists()? {
                    reasons.push(RestoreConflictReason::CatalogRowOnly {
                        existing_file_id: fid,
                        existing_content_id: cid_opt,
                        existing_presence: presence,
                    });
                    CatalogDestPlan::Unregistered
                } else {
                    reasons.push(RestoreConflictReason::CatalogOccupiedByOther {
                        existing_file_id: fid,
                        existing_content_id: cid_opt,
                    });
                    CatalogDestPlan::Unregistered
                }
            }
        };

        if reasons.is_empty() {
            Ok(Ok(plan))
        } else {
            Ok(Err(reasons))
        }
    }

    /// Safely restore an active retained file (Trash or Quarantine) after verifying the live held
    /// entity, resolving current `asset_contents` membership + `restore_role`, and checking all
    /// destination conflicts without ever auto-overwriting.
    pub fn restore_retained(
        &self,
        req: &RestoreRetainedRequest<'_>,
    ) -> DbResult<RestoreRetainedOutcome> {
        self.restore_retained_inner(req, &RetentionTestHooks::default())
    }

    pub(super) fn restore_retained_inner(
        &self,
        req: &RestoreRetainedRequest<'_>,
        hooks: &RetentionTestHooks<'_>,
    ) -> DbResult<RestoreRetainedOutcome> {
        if req.conflict_choice == RestoreConflictChoice::Cancel {
            return Ok(RestoreRetainedOutcome::Cancelled {
                event_id: req.event_id,
            });
        }

        let active = self.get_active_retention(req.event_id)?.ok_or_else(|| {
            DbError::InvalidInput(format!(
                "no active retained entity found for event_id #{}",
                req.event_id
            ))
        })?;
        verify_content_matches_history_in_tx(
            &self.conn,
            active.content_id,
            active.hash_algo,
            &active.hash_hex,
            active.bytes,
        )?;

        // Step A: Verify live held entity (must be writable because restore removes held copy on commit).
        let (entity_status, _) = self.probe_retained_entity_live(
            &active,
            req.host_id,
            StoragePolicy::ManagedWrite,
            req.identity_req,
            req.dry_run,
        )?;
        if !matches!(entity_status, RetentionEntityStatus::VerifiedPresent { .. }) {
            return Ok(RestoreRetainedOutcome::EntityUnusable {
                event_id: req.event_id,
                status: entity_status,
            });
        }

        let held_assess = self.verify_live_for_operation(
            &active.storage_id,
            req.host_id,
            StoragePolicy::ManagedWrite,
            req.identity_req,
            false,
            req.dry_run,
        )?;
        let held_root = held_assess.root_path.ok_or_else(|| {
            DbError::InvalidInput(format!(
                "verified held storage '{}' has no mount root on host '{}'",
                active.storage_id, req.host_id
            ))
        })?;
        let held_expected = ExpectedMount {
            storage_id: active.storage_id.clone(),
            root_path: held_root.clone(),
            expected_volume_id: held_assess.storage.volume_id.clone(),
        };
        let held_path = ensure_path_contained_in_root(&held_root, &active.held_path, true)?;

        // Step B: Resolve target destination (original path or caller's explicit alternate path).
        let (dst_storage_id, dst_rel_path, is_original_target) = match &req.conflict_choice {
            RestoreConflictChoice::RequireExplicitChoice => (
                active.original_storage.clone(),
                active.original_path.clone(),
                true,
            ),
            RestoreConflictChoice::RestoreToAlternate {
                dst_storage_id,
                dst_rel_path,
            } => (
                dst_storage_id.clone(),
                dst_rel_path.clone(),
                dst_storage_id == &active.original_storage
                    && dst_rel_path == &active.original_path,
            ),
            RestoreConflictChoice::Cancel => unreachable!(),
        };

        // Always validate both DB-sourced and user-supplied destination rel_paths + containment!
        validate_safe_rel_path(&dst_rel_path)?;
        ensure_no_pending_journal_for_path(&self.conn, &active.storage_id, &active.held_path, None)?;
        ensure_held_path_not_shadowed_by_live_file(
            &self.conn,
            active.storage_key,
            &active.storage_id,
            &active.held_path,
        )?;
        ensure_no_pending_journal_for_path(&self.conn, &dst_storage_id, &dst_rel_path, None)?;
        let dst_assess = self.verify_live_for_operation(
            &dst_storage_id,
            req.host_id,
            StoragePolicy::ManagedWrite,
            req.identity_req,
            false,
            req.dry_run,
        )?;
        let dst_root = dst_assess.root_path.ok_or_else(|| {
            DbError::InvalidInput(format!(
                "verified destination storage '{dst_storage_id}' has no mount root on host '{}'",
                req.host_id
            ))
        })?;
        let dst_sk = require_storage_key(&self.conn, &dst_storage_id)?;
        let dst_expected = ExpectedMount {
            storage_id: dst_storage_id.clone(),
            root_path: dst_root.clone(),
            expected_volume_id: dst_assess.storage.volume_id.clone(),
        };
        let dst_path = ensure_path_contained_in_root(&dst_root, &dst_rel_path, false)?;

        // Inspect all catalog & disk conflicts; NEVER auto-overwrite!
        let initial_plan = match Self::inspect_restore_destination_conflicts(
            &self.conn,
            &active,
            is_original_target,
            &held_path,
            dst_sk,
            &dst_root,
            &dst_rel_path,
        )? {
            Ok(plan) => plan,
            Err(reasons) => {
                return Ok(RestoreRetainedOutcome::Conflict {
                    event_id: req.event_id,
                    dst_storage_id,
                    dst_rel_path,
                    reasons,
                });
            }
        };

        check_free_space(
            &dst_root,
            &dst_storage_id,
            active.bytes,
            req.min_free_bytes,
            req.available_bytes_override,
        )?;

        // Resolve current Asset ownership from live `asset_contents` (never trust historical source_asset alone).
        let current_asset_id = resolve_current_asset_for_content(&self.conn, active.content_id)?;

        if req.dry_run {
            return Ok(RestoreRetainedOutcome::Restored {
                dry_run: true,
                event_id: req.event_id,
                restored_file_id: match initial_plan {
                    CatalogDestPlan::Placeholder { file_id } => Some(file_id),
                    CatalogDestPlan::Unregistered => None,
                },
                asset_id: current_asset_id,
                dst_storage_id,
                dst_rel_path,
                restore_role: active.restore_role,
                journal_id: None,
            });
        }

        // Step C: Execute under D10a journal with full mount/permission/content re-verification.
        let op_type = match active.kind {
            RetentionKind::Trash => JournalOpType::TrashRestore,
            RetentionKind::Quarantine => JournalOpType::Restore,
        };
        let recovery_meta = encode_d9_recovery_meta(&serde_json::json!({
            "op": op_type.as_str(),
            "event_id": req.event_id,
            "dst_storage_id": dst_storage_id,
            "dst_rel_path": dst_rel_path,
            "restore_role": active.restore_role,
        }));
        let journal_id = self.insert_journal_entry(&JournalEntryInput {
            op_group_id: req.op_group_id.to_string(),
            op_type,
            state: JournalState::Planned,
            host_id: Some(req.host_id.to_string()),
            asset_id: current_asset_id,
            file_id: None,
            src_storage_id: Some(active.storage_id.clone()),
            src_rel_path: Some(active.held_path.clone()),
            dst_storage_id: Some(dst_storage_id.clone()),
            dst_rel_path: Some(dst_rel_path.clone()),
            expected_algo: Some(active.hash_algo.as_str().to_string()),
            expected_hash: Some(active.hash_hex.clone()),
            actual_hash: None,
            byte_size: Some(active.bytes as i64),
            error_message: Some(recovery_meta),
        })?;

        if let Some(hook) = hooks.after_planned {
            hook(&held_root, &dst_root);
        }

        let mut observed_actual_hash: Option<String> = None;
        let mut active_tmp: Option<OwnedTmpFile> = None;
        let copy_and_verify_res = (|| -> DbResult<()> {
            self.reverify_expected_mount_live(
                &held_expected,
                req.host_id,
                StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            self.reverify_expected_mount_live(
                &dst_expected,
                req.host_id,
                StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&held_root, &active.held_path, true)?;
            ensure_path_contained_in_root(&dst_root, &dst_rel_path, false)?;

            // Re-check conflicts after Planned (guards against another process creating dst after selection).
            if let Err(reasons) = Self::inspect_restore_destination_conflicts(
                &self.conn,
                &active,
                is_original_target,
                &held_path,
                dst_sk,
                &dst_root,
                &dst_rel_path,
            )? {
                return Err(DbError::InvalidInput(format!(
                    "refusing restore: destination conflict appeared after planning ({reasons:?})"
                )));
            }

            if let Some(parent) = dst_path.parent() {
                fs::create_dir_all(parent)?;
            }
            ensure_path_contained_in_root(&dst_root, &dst_rel_path, false)?;

            let tmp_name = make_owned_tmp_name(journal_id);
            let tmp_rel_path = make_tmp_rel_path(&dst_rel_path, &tmp_name);
            let tmp_path = ensure_path_contained_in_root(&dst_root, &tmp_rel_path, false)?;
            let copy_out =
                stream_copy_to_tmp(&held_path, &tmp_path, hooks.force_tmp_identity_none);
            if copy_out.created {
                active_tmp = Some(OwnedTmpFile {
                    path: tmp_path.clone(),
                    rel_path: tmp_rel_path.clone(),
                    identity: copy_out.identity,
                });
            }
            copy_out.result?;

            self.update_journal_state(journal_id, JournalState::Copied, None, None)?;

            if let Some(hook) = hooks.after_copied_before_verify {
                hook(&tmp_path, &dst_root);
            }

            self.reverify_expected_mount_live(
                &dst_expected,
                req.host_id,
                StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&dst_root, &tmp_rel_path, true)?;

            let (ver_sz, ver_hash) = hash_file_with_algo(&tmp_path, active.hash_algo)?;
            observed_actual_hash = Some(ver_hash.clone());
            if ver_sz != active.bytes || ver_hash != active.hash_hex {
                return Err(DbError::InvalidInput(format!(
                    "restore copy verification hash mismatch: expected {}:{}, got {ver_sz}:{ver_hash}",
                    active.bytes, active.hash_hex
                )));
            }

            if let Some(hook) = hooks.after_verify_before_publish {
                hook(&tmp_path, &dst_path);
            }

            self.reverify_expected_mount_live(
                &dst_expected,
                req.host_id,
                StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&dst_root, &dst_rel_path, false)?;
            ensure_path_contained_in_root(&dst_root, &tmp_rel_path, true)?;
            ensure_path_contained_in_root(&held_root, &active.held_path, true)?;

            let Some(tmp_for_pub) = active_tmp.clone() else {
                return Err(DbError::InvalidInput(
                    "missing owned temporary file record before restore publish".into(),
                ));
            };
            match publish_tmp_exclusively(&tmp_for_pub, &dst_path)? {
                PublishOutcome::Published => {
                    active_tmp = None;
                }
                PublishOutcome::AlreadyExists => {
                    active_tmp = None;
                    // Another process created destination right before publish -> preserve BOTH!
                    return Err(DbError::InvalidInput(format!(
                        "refusing restore: concurrent destination conflict at '{}' (both held entity and destination preserved)",
                        dst_path.display()
                    )));
                }
            }

            if let Some(hook) = hooks.after_publish_before_verified {
                hook(&held_path, &dst_path);
            }

            ensure_path_contained_in_root(&dst_root, &dst_rel_path, true)?;
            if is_same_physical_file(&held_path, &dst_path)? {
                return Err(DbError::InvalidInput(
                    "refusing restore: published destination is the same physical file as held entity"
                        .into(),
                ));
            }
            let (pub_sz, pub_hash) = hash_file_with_algo(&dst_path, active.hash_algo)?;
            observed_actual_hash = Some(pub_hash.clone());
            if pub_sz != active.bytes || pub_hash != active.hash_hex {
                return Err(DbError::InvalidInput(format!(
                    "restore published destination hash mismatch: expected {}:{}, got {pub_sz}:{pub_hash}",
                    active.bytes, active.hash_hex
                )));
            }

            self.reverify_expected_mount_live(
                &held_expected,
                req.host_id,
                StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            self.reverify_expected_mount_live(
                &dst_expected,
                req.host_id,
                StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            self.update_journal_state(
                journal_id,
                JournalState::Verified,
                observed_actual_hash.as_deref(),
                None,
            )?;

            if let Some(hook) = hooks.after_verified_before_remove_src {
                hook(&held_root, &dst_root);
            }

            // Re-verify BOTH mounts, write permissions, path containment, and content hashes
            // right before acquiring the commit lock and removing the held entity!
            self.reverify_expected_mount_live(
                &held_expected,
                req.host_id,
                StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            self.reverify_expected_mount_live(
                &dst_expected,
                req.host_id,
                StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&held_root, &active.held_path, true)?;
            ensure_path_contained_in_root(&dst_root, &dst_rel_path, true)?;
            if is_same_physical_file(&held_path, &dst_path)? {
                return Err(DbError::InvalidInput(
                    "refusing held removal: held entity and destination are the same physical file"
                        .into(),
                ));
            }
            let (final_dst_sz, final_dst_hash) = hash_file_with_algo(&dst_path, active.hash_algo)?;
            observed_actual_hash = Some(final_dst_hash.clone());
            if final_dst_sz != active.bytes || final_dst_hash != active.hash_hex {
                return Err(DbError::InvalidInput(
                    "refusing held removal: restored destination changed before held removal"
                        .into(),
                ));
            }
            let (final_held_sz, final_held_hash) =
                hash_file_with_algo(&held_path, active.hash_algo)?;
            if final_held_sz != active.bytes || final_held_hash != active.hash_hex {
                return Err(DbError::InvalidInput(
                    "refusing held removal: held entity changed externally before removal".into(),
                ));
            }
            Ok(())
        })();

        if let Err(err) = copy_and_verify_res {
            let mut err_msg = err.to_string();
            if let Some(ref tmp) = active_tmp {
                if let Some(note) = self.safe_cleanup_owned_tmp(
                    &dst_expected,
                    req.host_id,
                    StoragePolicy::ManagedWrite,
                    req.identity_req,
                    false,
                    tmp,
                ) {
                    err_msg = format!("{err_msg}; {note}");
                }
            }
            let _ = self.update_journal_state(
                journal_id,
                JournalState::Failed,
                observed_actual_hash.as_deref(),
                Some(&err_msg),
            );
            return Err(err);
        }

        // Step D: Single IMMEDIATE write transaction covering held removal + journal commit +
        // conditional `files` registration/update + closing `retention_history`/`retained` +
        // Asset representative recomputation + catalog_generation bump.
        let now = now_utc_ns()?;
        let (file_name, file_stem, ext) = split_rel_path_parts(&dst_rel_path);
        let dst_mtime_ns = fs::metadata(&dst_path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
            .unwrap_or(now);

        let mut held_removed = false;
        let commit_res = (|| -> DbResult<(i64, Option<i64>)> {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            ensure_journal_verified_pending_in_tx(&tx, journal_id, None)?;

            // Confirm `retained` row is still active and unchanged.
            let live_retained: Option<(i64, String)> = tx
                .query_row(
                    "SELECT r.content_id, r.restore_role
                     FROM retained r
                     JOIN retention_history h ON h.event_id = r.event_id
                     WHERE r.event_id = ?1 AND h.outcome IS NULL",
                    params![req.event_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((live_cid, live_restore_role)) = live_retained else {
                return Err(DbError::InvalidInput(format!(
                    "refusing restore commit: event #{} is no longer active",
                    req.event_id
                )));
            };
            if live_cid != active.content_id {
                return Err(DbError::InvalidInput(format!(
                    "refusing restore commit: event #{} content_id changed concurrently",
                    req.event_id
                )));
            }
            ensure_held_path_not_shadowed_by_live_file(
                &tx,
                active.storage_key,
                &active.storage_id,
                &active.held_path,
            )?;

            // Re-check BOTH `retained` reservations and `files` catalog inside the IMMEDIATE lock (Unicode-aware)!
            if let Some((ev_id, held)) = find_retained_reservation(&tx, dst_sk, &dst_rel_path)? {
                return Err(DbError::InvalidInput(format!(
                    "refusing restore commit: destination '{dst_storage_id}:{dst_rel_path}' is reserved by active retained event #{ev_id} ('{held}')"
                )));
            }
            if let Some(other) = find_case_insensitive_file_collision(&tx, dst_sk, &dst_rel_path)? {
                return Err(DbError::InvalidInput(format!(
                    "refusing restore commit: case-insensitive catalog collision with '{other}'"
                )));
            }
            let cat_row: Option<(i64, Option<i64>, String, String)> = tx
                .query_row(
                    "SELECT id, content_id, presence, role
                     FROM files
                     WHERE storage_key = ?1 AND rel_path = ?2",
                    params![dst_sk, dst_rel_path],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?;
            let tx_plan = match cat_row {
                None => CatalogDestPlan::Unregistered,
                Some((fid, cid_opt, presence, role))
                    if is_original_target
                        && Some(fid) == active.source_file
                        && cid_opt == Some(active.content_id)
                        && presence == "missing"
                        && role == active.kind.placeholder_file_role() =>
                {
                    CatalogDestPlan::Placeholder { file_id: fid }
                }
                Some((fid, cid_opt, presence, role)) => {
                    return Err(DbError::InvalidInput(format!(
                        "refusing restore commit: catalog path '{dst_storage_id}:{dst_rel_path}' is occupied by file #{fid} (content_id={cid_opt:?}, presence='{presence}', role='{role}')"
                    )));
                }
            };

            fs::remove_file(&held_path)?;
            held_removed = true;

            if let Some(hook) = hooks.after_remove_src_before_db_commit {
                hook(&held_root, &dst_root);
            }

            commit_journal_in_tx(&tx, journal_id, observed_actual_hash.as_deref(), now)?;

            // Resolve CURRENT asset ownership inside the commit transaction (reflects any prior merge).
            let tx_asset_id = resolve_current_asset_for_content(&tx, active.content_id)?;
            let restored_file_id = match tx_plan {
                CatalogDestPlan::Placeholder { file_id } => {
                    let affected = tx.execute(
                        "UPDATE files
                         SET asset_id = ?1,
                             role = ?2,
                             presence = 'present',
                             byte_size = ?3,
                             mtime_ns = ?4,
                             updated_at = ?5,
                             last_seen_at = ?5,
                             last_verified_at = ?5
                         WHERE id = ?6
                           AND storage_key = ?7
                           AND rel_path = ?8
                           AND content_id = ?9
                           AND presence = 'missing'
                           AND role = ?10",
                        params![
                            tx_asset_id,
                            live_restore_role,
                            active.bytes as i64,
                            dst_mtime_ns,
                            now,
                            file_id,
                            dst_sk,
                            dst_rel_path,
                            active.content_id,
                            active.kind.placeholder_file_role(),
                        ],
                    )?;
                    if affected != 1 {
                        return Err(DbError::InvalidInput(format!(
                            "refusing restore commit: conditional placeholder update affected {affected} row(s) for file #{file_id}"
                        )));
                    }
                    file_id
                }
                CatalogDestPlan::Unregistered => {
                    tx.execute(
                        "INSERT INTO files (
                            storage_key, rel_path, file_name, file_stem, ext,
                            byte_size, mtime_ns, ctime_ns, content_id, asset_id,
                            role, presence, created_at, updated_at, last_seen_at, last_verified_at
                         ) VALUES (
                            ?1, ?2, ?3, ?4, ?5,
                            ?6, ?7, NULL, ?8, ?9,
                            ?10, 'present', ?11, ?11, ?11, ?11
                         )",
                        params![
                            dst_sk,
                            dst_rel_path,
                            file_name,
                            file_stem,
                            ext,
                            active.bytes as i64,
                            dst_mtime_ns,
                            active.content_id,
                            tx_asset_id,
                            live_restore_role,
                            now,
                        ],
                    )?;
                    tx.last_insert_rowid()
                }
            };

            close_retention_event_in_tx(&tx, req.event_id, RetentionOutcome::Restored, now)?;

            if let Some(aid) = tx_asset_id {
                let _ = recompute_asset_metadata_in_tx(&tx, aid, true)?;
            }
            bump_catalog_generation(&tx)?;
            tx.commit()?;
            Ok((restored_file_id, tx_asset_id))
        })();

        match commit_res {
            Ok((restored_file_id, final_asset_id)) => Ok(RestoreRetainedOutcome::Restored {
                dry_run: false,
                event_id: req.event_id,
                restored_file_id: Some(restored_file_id),
                asset_id: final_asset_id,
                dst_storage_id,
                dst_rel_path,
                restore_role: active.restore_role,
                journal_id: Some(journal_id),
            }),
            Err(err) => {
                if held_removed {
                    record_d9_commit_error_preserving_verified_pending(
                        &self.conn,
                        journal_id,
                        observed_actual_hash.as_deref(),
                        &err.to_string(),
                    );
                } else {
                    let _ = self.update_journal_state(
                        journal_id,
                        JournalState::Failed,
                        observed_actual_hash.as_deref(),
                        Some(&err.to_string()),
                    );
                }
                Err(err)
            }
        }
    }
}
