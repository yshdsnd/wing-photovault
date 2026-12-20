use std::fs;

use rusqlite::{params, Transaction, TransactionBehavior};

use super::guards::{
    count_other_present_copies, ensure_held_path_not_shadowed_by_live_file,
    ensure_no_pending_journal_for_path, ensure_retention_dest_unreserved, rel_paths_case_eq,
    verify_content_matches_history_in_tx,
};
use super::history::{
    close_retention_event_in_tx, encode_d9_recovery_meta, insert_retention_and_entity_in_tx,
    record_d9_commit_error_preserving_verified_pending,
};
use super::types::{
    QuarantineToTrashOutcome, QuarantineToTrashRequest, RetentionEntityStatus, RetentionKind,
    RetentionOutcome,
};
use super::RetentionTestHooks;
use crate::error::{DbError, DbResult};
use crate::model::{JournalEntryInput, JournalOpType, JournalState};
use crate::repo::assets::bump_catalog_generation;
use crate::repo::file_ops::{
    check_free_space, hash_file_with_algo, is_same_physical_file, make_owned_tmp_name,
    make_tmp_rel_path, publish_tmp_exclusively, stream_copy_to_tmp, ExpectedMount, OwnedTmpFile,
    PublishOutcome,
};
use crate::repo::journal::{
    commit_journal_in_tx, ensure_journal_verified_pending_in_tx,
};
use crate::repo::storage::{
    ensure_path_contained_in_root, require_storage_key, validate_safe_rel_path, StoragePolicy,
};
use crate::repo::time::now_utc_ns;
use crate::Database;

impl Database {
    /// Safely move an active Quarantine entity into Trash: closes the Quarantine history row
    /// (`outcome = 'trashed'`, removes old `retained`), allocates a new `retention_seq.trash`
    /// `legacy_id`, and inserts a new active Trash history + `retained` (`observation = 'unknown'`).
    /// Re-running on an already-closed Quarantine event is rejected (no duplicate/reuse).
    pub fn move_quarantine_to_trash(
        &self,
        req: &QuarantineToTrashRequest<'_>,
    ) -> DbResult<QuarantineToTrashOutcome> {
        self.move_quarantine_to_trash_inner(req, &RetentionTestHooks::default())
    }

    pub(super) fn move_quarantine_to_trash_inner(
        &self,
        req: &QuarantineToTrashRequest<'_>,
        hooks: &RetentionTestHooks<'_>,
    ) -> DbResult<QuarantineToTrashOutcome> {
        validate_safe_rel_path(req.new_trash_held_rel_path)?;

        let active = self
            .get_active_retention(req.quarantine_event_id)?
            .ok_or_else(|| {
                DbError::InvalidInput(format!(
                    "refusing quarantine_to_trash: event #{} is not an active retained entry",
                    req.quarantine_event_id
                ))
            })?;
        if active.kind != RetentionKind::Quarantine {
            return Err(DbError::InvalidInput(format!(
                "refusing quarantine_to_trash: event #{} has kind '{}', expected 'quarantine'",
                req.quarantine_event_id,
                active.kind.as_str()
            )));
        }
        let history = self
            .get_retention_history(req.quarantine_event_id)?
            .ok_or_else(|| {
                DbError::InvalidInput(format!(
                    "missing retention_history for event #{}",
                    req.quarantine_event_id
                ))
            })?;
        verify_content_matches_history_in_tx(
            &self.conn,
            active.content_id,
            active.hash_algo,
            &active.hash_hex,
            active.bytes,
        )?;

        if rel_paths_case_eq(&active.held_path, req.new_trash_held_rel_path) {
            return Err(DbError::InvalidInput(format!(
                "refusing quarantine_to_trash: new trash path '{}' matches current quarantine path",
                req.new_trash_held_rel_path
            )));
        }

        let (entity_status, _) = self.probe_retained_entity_live(
            &active,
            req.host_id,
            StoragePolicy::ManagedWrite,
            req.identity_req,
            req.dry_run,
        )?;
        if !matches!(entity_status, RetentionEntityStatus::VerifiedPresent { .. }) {
            return Ok(QuarantineToTrashOutcome {
                dry_run: req.dry_run,
                closed_quarantine_event_id: req.quarantine_event_id,
                new_trash_event_id: None,
                new_trash_legacy_id: None,
                journal_id: None,
                entity_unusable: Some(entity_status),
            });
        }

        let assess = self.verify_live_for_operation(
            &active.storage_id,
            req.host_id,
            StoragePolicy::ManagedWrite,
            req.identity_req,
            false,
            req.dry_run,
        )?;
        let root = assess.root_path.ok_or_else(|| {
            DbError::InvalidInput(format!(
                "verified storage '{}' has no mount root on host '{}'",
                active.storage_id, req.host_id
            ))
        })?;
        let expected_mount = ExpectedMount {
            storage_id: active.storage_id.clone(),
            root_path: root.clone(),
            expected_volume_id: assess.storage.volume_id.clone(),
        };

        let old_held_path = ensure_path_contained_in_root(&root, &active.held_path, true)?;
        let new_held_path =
            ensure_path_contained_in_root(&root, req.new_trash_held_rel_path, false)?;
        if is_same_physical_file(&old_held_path, &new_held_path)? {
            return Err(DbError::InvalidInput(
                "refusing quarantine_to_trash: destination refers to same physical file".into(),
            ));
        }
        if new_held_path.try_exists()? {
            return Err(DbError::InvalidInput(format!(
                "refusing quarantine_to_trash: destination '{}' already exists on disk",
                new_held_path.display()
            )));
        }
        ensure_no_pending_journal_for_path(&self.conn, &active.storage_id, &active.held_path, None)?;
        ensure_held_path_not_shadowed_by_live_file(
            &self.conn,
            active.storage_key,
            &active.storage_id,
            &active.held_path,
        )?;
        ensure_no_pending_journal_for_path(
            &self.conn,
            &active.storage_id,
            req.new_trash_held_rel_path,
            None,
        )?;
        ensure_retention_dest_unreserved(
            &self.conn,
            active.storage_key,
            &active.storage_id,
            req.new_trash_held_rel_path,
        )?;

        check_free_space(
            &root,
            &active.storage_id,
            active.bytes,
            req.min_free_bytes,
            req.available_bytes_override,
        )?;

        if req.dry_run {
            return Ok(QuarantineToTrashOutcome {
                dry_run: true,
                closed_quarantine_event_id: req.quarantine_event_id,
                new_trash_event_id: None,
                new_trash_legacy_id: None,
                journal_id: None,
                entity_unusable: None,
            });
        }

        let recovery_meta = encode_d9_recovery_meta(&serde_json::json!({
            "op": "quarantine_to_trash",
            "source_event_id": req.quarantine_event_id,
            "reason": req.reason,
            "expires_ns": req.expires_ns,
            "restore_role": active.restore_role,
        }));
        let journal_id = self.insert_journal_entry(&JournalEntryInput {
            op_group_id: req.op_group_id.to_string(),
            op_type: JournalOpType::QuarantineToTrash,
            state: JournalState::Planned,
            host_id: Some(req.host_id.to_string()),
            asset_id: active.asset_id,
            file_id: None,
            src_storage_id: Some(active.storage_id.clone()),
            src_rel_path: Some(active.held_path.clone()),
            dst_storage_id: Some(active.storage_id.clone()),
            dst_rel_path: Some(req.new_trash_held_rel_path.to_string()),
            expected_algo: Some(active.hash_algo.as_str().to_string()),
            expected_hash: Some(active.hash_hex.clone()),
            actual_hash: None,
            byte_size: Some(active.bytes as i64),
            error_message: Some(recovery_meta),
        })?;

        if let Some(hook) = hooks.after_planned {
            hook(&old_held_path, &new_held_path);
        }

        let mut observed_actual_hash: Option<String> = None;
        let mut active_tmp: Option<OwnedTmpFile> = None;
        let copy_res = (|| -> DbResult<()> {
            self.reverify_expected_mount_live(
                &expected_mount,
                req.host_id,
                StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&root, &active.held_path, true)?;
            ensure_path_contained_in_root(&root, req.new_trash_held_rel_path, false)?;
            if let Some(parent) = new_held_path.parent() {
                fs::create_dir_all(parent)?;
            }
            ensure_path_contained_in_root(&root, req.new_trash_held_rel_path, false)?;

            let tmp_name = make_owned_tmp_name(journal_id);
            let tmp_rel_path = make_tmp_rel_path(req.new_trash_held_rel_path, &tmp_name);
            let tmp_path = ensure_path_contained_in_root(&root, &tmp_rel_path, false)?;
            let copy_out =
                stream_copy_to_tmp(&old_held_path, &tmp_path, hooks.force_tmp_identity_none);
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
                hook(&tmp_path, &root);
            }

            self.reverify_expected_mount_live(
                &expected_mount,
                req.host_id,
                StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&root, &tmp_rel_path, true)?;
            let (ver_sz, ver_hash) = hash_file_with_algo(&tmp_path, active.hash_algo)?;
            observed_actual_hash = Some(ver_hash.clone());
            if ver_sz != active.bytes || ver_hash != active.hash_hex {
                return Err(DbError::InvalidInput(format!(
                    "quarantine_to_trash copy hash mismatch: expected {}:{}, got {ver_sz}:{ver_hash}",
                    active.bytes, active.hash_hex
                )));
            }

            if let Some(hook) = hooks.after_verify_before_publish {
                hook(&tmp_path, &new_held_path);
            }

            self.reverify_expected_mount_live(
                &expected_mount,
                req.host_id,
                StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&root, req.new_trash_held_rel_path, false)?;
            ensure_path_contained_in_root(&root, &tmp_rel_path, true)?;

            let Some(tmp_for_pub) = active_tmp.clone() else {
                return Err(DbError::InvalidInput(
                    "missing owned temporary file record".into(),
                ));
            };
            match publish_tmp_exclusively(&tmp_for_pub, &new_held_path)? {
                PublishOutcome::Published => {
                    active_tmp = None;
                }
                PublishOutcome::AlreadyExists => {
                    active_tmp = None;
                    return Err(DbError::InvalidInput(format!(
                        "refusing quarantine_to_trash: destination '{}' appeared concurrently",
                        new_held_path.display()
                    )));
                }
            }

            let (pub_sz, pub_hash) = hash_file_with_algo(&new_held_path, active.hash_algo)?;
            observed_actual_hash = Some(pub_hash.clone());
            if pub_sz != active.bytes || pub_hash != active.hash_hex {
                return Err(DbError::InvalidInput(
                    "quarantine_to_trash published file hash mismatch".into(),
                ));
            }
            self.reverify_expected_mount_live(
                &expected_mount,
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
                hook(&old_held_path, &new_held_path);
            }

            self.reverify_expected_mount_live(
                &expected_mount,
                req.host_id,
                StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&root, &active.held_path, true)?;
            ensure_path_contained_in_root(&root, req.new_trash_held_rel_path, true)?;
            if is_same_physical_file(&old_held_path, &new_held_path)? {
                return Err(DbError::InvalidInput(
                    "refusing removal: old quarantine file and new trash file refer to the same physical file".into(),
                ));
            }
            let (chk_new_sz, chk_new_hash) = hash_file_with_algo(&new_held_path, active.hash_algo)?;
            if chk_new_sz != active.bytes || chk_new_hash != active.hash_hex {
                return Err(DbError::InvalidInput(
                    "refusing removal: new trash copy changed before old quarantine removal".into(),
                ));
            }
            let (chk_old_sz, chk_old_hash) = hash_file_with_algo(&old_held_path, active.hash_algo)?;
            if chk_old_sz != active.bytes || chk_old_hash != active.hash_hex {
                return Err(DbError::InvalidInput(format!(
                    "refusing removal: old quarantine entity changed externally before removal (expected {}:{}, got {chk_old_sz}:{chk_old_hash})",
                    active.bytes, active.hash_hex
                )));
            }
            Ok(())
        })();

        if let Err(err) = copy_res {
            let mut err_msg = err.to_string();
            if let Some(ref tmp) = active_tmp {
                if let Some(note) = self.safe_cleanup_owned_tmp(
                    &expected_mount,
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

        let now = now_utc_ns()?;
        let mut old_removed = false;
        let commit_res = (|| -> DbResult<(i64, i64)> {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            ensure_journal_verified_pending_in_tx(&tx, journal_id, None)?;

            // Confirm the quarantine event is still open and unchanged, and destination is still unreserved.
            let still_open: bool = tx.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM retained r
                    JOIN retention_history h ON h.event_id = r.event_id
                    WHERE r.event_id = ?1
                      AND r.storage_key = ?2
                      AND r.held_path = ?3
                      AND r.content_id = ?4
                      AND h.kind = 'quarantine'
                      AND h.outcome IS NULL
                 )",
                params![
                    req.quarantine_event_id,
                    active.storage_key,
                    active.held_path,
                    active.content_id
                ],
                |r| r.get(0),
            )?;
            if !still_open {
                return Err(DbError::InvalidInput(format!(
                    "refusing quarantine_to_trash commit: event #{} is no longer active or changed concurrently",
                    req.quarantine_event_id
                )));
            }
            ensure_retention_dest_unreserved(
                &tx,
                active.storage_key,
                &active.storage_id,
                req.new_trash_held_rel_path,
            )?;
            ensure_held_path_not_shadowed_by_live_file(
                &tx,
                active.storage_key,
                &active.storage_id,
                &active.held_path,
            )?;

            fs::remove_file(&old_held_path)?;
            old_removed = true;

            if let Some(hook) = hooks.after_remove_src_before_db_commit {
                hook(&old_held_path, &new_held_path);
            }

            commit_journal_in_tx(&tx, journal_id, observed_actual_hash.as_deref(), now)?;

            close_retention_event_in_tx(
                &tx,
                req.quarantine_event_id,
                RetentionOutcome::Trashed,
                now,
            )?;

            let other_copies = count_other_present_copies(&tx, active.content_id, None)?;
            let (new_event_id, new_legacy_id) = insert_retention_and_entity_in_tx(
                &tx,
                RetentionKind::Trash,
                history.source_file,
                history.source_asset,
                active.content_id,
                active.storage_key,
                &active.storage_id,
                &history.original_path,
                &history.original_role,
                req.new_trash_held_rel_path,
                active.hash_algo,
                &active.hash_hex,
                active.bytes,
                req.reason,
                Some(other_copies == 0),
                now,
                req.expires_ns,
                &active.restore_role,
            )?;

            // Update the original placeholder `files` row from 'quarantined' -> 'trashed' ONLY if
            // it still matches exact (source_file, original_storage, original_path, content_id,
            // presence='missing', role='quarantined'). Never touches missing/reused live rows!
            if let Some(src_fid) = history.source_file {
                if let Ok(orig_sk) = require_storage_key(&tx, &history.storage) {
                    tx.execute(
                        "UPDATE files
                         SET role = 'trashed', updated_at = ?1
                         WHERE id = ?2
                           AND storage_key = ?3
                           AND rel_path = ?4
                           AND content_id = ?5
                           AND presence = 'missing'
                           AND role = 'quarantined'",
                        params![
                            now,
                            src_fid,
                            orig_sk,
                            history.original_path,
                            active.content_id
                        ],
                    )?;
                }
            }

            bump_catalog_generation(&tx)?;
            tx.commit()?;
            Ok((new_event_id, new_legacy_id))
        })();

        match commit_res {
            Ok((new_event_id, new_legacy_id)) => Ok(QuarantineToTrashOutcome {
                dry_run: false,
                closed_quarantine_event_id: req.quarantine_event_id,
                new_trash_event_id: Some(new_event_id),
                new_trash_legacy_id: Some(new_legacy_id),
                journal_id: Some(journal_id),
                entity_unusable: None,
            }),
            Err(err) => {
                if old_removed {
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
