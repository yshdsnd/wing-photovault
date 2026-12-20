use std::fs;

use rusqlite::{params, Transaction, TransactionBehavior};

use super::guards::{
    ensure_held_path_not_shadowed_by_live_file, ensure_no_pending_journal_for_path,
    verify_content_matches_history_in_tx,
};
use super::history::{
    close_retention_event_in_tx, encode_d9_recovery_meta,
    record_d9_commit_error_preserving_verified_pending, resolve_current_asset_for_content,
};
use super::types::{
    DeleteRetainedOutcome, DeleteRetainedRequest, RetentionEntityStatus, RetentionOutcome,
};
use super::RetentionTestHooks;
use crate::error::{DbError, DbResult};
use crate::model::{JournalEntryInput, JournalOpType, JournalState};
use crate::repo::assets::bump_catalog_generation;
use crate::repo::file_ops::{hash_file_with_algo, ExpectedMount};
use crate::repo::journal::{
    commit_journal_in_tx, ensure_journal_verified_pending_in_tx,
};
use crate::repo::metadata::recompute_asset_metadata_in_tx;
use crate::repo::storage::{ensure_path_contained_in_root, StoragePolicy};
use crate::repo::time::now_utc_ns;
use crate::Database;

impl Database {
    /// Permanently delete a verified active retained file, closing `retention_history` with
    /// `outcome = 'deleted'` and removing ONLY its `retained` row.
    ///
    /// Refuses deletion if the entity/content cannot be verified (returns `EntityUnusable` with
    /// exact reason), or if it is the last surviving copy while `allow_last_copy == false`.
    pub fn permanently_delete_retained(
        &self,
        req: &DeleteRetainedRequest<'_>,
    ) -> DbResult<DeleteRetainedOutcome> {
        self.permanently_delete_retained_inner(req, &RetentionTestHooks::default())
    }

    pub(super) fn permanently_delete_retained_inner(
        &self,
        req: &DeleteRetainedRequest<'_>,
        hooks: &RetentionTestHooks<'_>,
    ) -> DbResult<DeleteRetainedOutcome> {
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
        ensure_no_pending_journal_for_path(&self.conn, &active.storage_id, &active.held_path, None)?;
        ensure_held_path_not_shadowed_by_live_file(
            &self.conn,
            active.storage_key,
            &active.storage_id,
            &active.held_path,
        )?;

        let (entity_status, _) = self.probe_retained_entity_live(
            &active,
            req.host_id,
            StoragePolicy::ManagedWrite,
            req.identity_req,
            req.dry_run,
        )?;
        if !matches!(entity_status, RetentionEntityStatus::VerifiedPresent { .. }) {
            return Ok(DeleteRetainedOutcome::EntityUnusable {
                event_id: req.event_id,
                status: entity_status,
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
        let held_path = ensure_path_contained_in_root(&root, &active.held_path, true)?;

        // When allow_last_copy == false, MUST live-verify an independent healthy copy on this host
        // (verified mount/volume, distinct physical file, exact size + hash). Never trust DB count alone!
        let verified_backup_copy = if !req.allow_last_copy {
            let found = self.verify_independent_live_healthy_copy(
                active.content_id,
                active.hash_algo,
                &active.hash_hex,
                active.bytes,
                &held_path,
                req.host_id,
                req.identity_req,
                req.dry_run,
            )?;
            if found.is_none() {
                return Err(DbError::InvalidInput(format!(
                    "refusing permanent delete of event #{}: no live-verified independent healthy copy of content_id #{} exists on host '{}' (allow_last_copy=false)",
                    req.event_id, active.content_id, req.host_id
                )));
            }
            found
        } else {
            None
        };

        if req.dry_run {
            return Ok(DeleteRetainedOutcome::Deleted {
                dry_run: true,
                event_id: req.event_id,
                journal_id: None,
            });
        }

        let recovery_meta = encode_d9_recovery_meta(&serde_json::json!({
            "op": "trash_delete",
            "event_id": req.event_id,
        }));
        let journal_id = self.insert_journal_entry(&JournalEntryInput {
            op_group_id: req.op_group_id.to_string(),
            op_type: JournalOpType::TrashDelete,
            state: JournalState::Planned,
            host_id: Some(req.host_id.to_string()),
            asset_id: active.asset_id,
            file_id: None,
            src_storage_id: Some(active.storage_id.clone()),
            src_rel_path: Some(active.held_path.clone()),
            dst_storage_id: Some(active.storage_id.clone()),
            dst_rel_path: Some(active.held_path.clone()),
            expected_algo: Some(active.hash_algo.as_str().to_string()),
            expected_hash: Some(active.hash_hex.clone()),
            actual_hash: Some(active.hash_hex.clone()),
            byte_size: Some(active.bytes as i64),
            error_message: Some(recovery_meta),
        })?;

        if let Some(hook) = hooks.after_planned {
            hook(&held_path, &held_path);
        }

        // Capture ALL pre-removal errors so we transition the journal to `failed` (clearing pending)
        // instead of leaving an orphaned `planned` row in `journal_pending`!
        let mut observed_hash: Option<String> = None;
        let pre_remove_res = (|| -> DbResult<String> {
            self.reverify_expected_mount_live(
                &expected_mount,
                req.host_id,
                StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&root, &active.held_path, true)?;
            if let Some(ref copy) = verified_backup_copy {
                self.reverify_healthy_copy_live(
                    copy,
                    active.hash_algo,
                    &active.hash_hex,
                    active.bytes,
                    &held_path,
                    req.host_id,
                    req.identity_req,
                )?;
            }
            let (chk_sz, chk_hash) = hash_file_with_algo(&held_path, active.hash_algo)?;
            observed_hash = Some(chk_hash.clone());
            if chk_sz != active.bytes || chk_hash != active.hash_hex {
                return Err(DbError::InvalidInput(format!(
                    "refusing permanent delete: held file changed before deletion (expected {}:{}, got {chk_sz}:{chk_hash})",
                    active.bytes, active.hash_hex
                )));
            }

            self.update_journal_state(
                journal_id,
                JournalState::Verified,
                Some(&chk_hash),
                None,
            )?;

            if let Some(hook) = hooks.after_verified_before_remove_src {
                hook(&held_path, &held_path);
            }

            // Re-verify mount, held entity, and independent healthy copy right before acquiring lock!
            self.reverify_expected_mount_live(
                &expected_mount,
                req.host_id,
                StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&root, &active.held_path, true)?;
            if let Some(ref copy) = verified_backup_copy {
                self.reverify_healthy_copy_live(
                    copy,
                    active.hash_algo,
                    &active.hash_hex,
                    active.bytes,
                    &held_path,
                    req.host_id,
                    req.identity_req,
                )?;
            }
            let (final_sz, final_hash) = hash_file_with_algo(&held_path, active.hash_algo)?;
            observed_hash = Some(final_hash.clone());
            if final_sz != active.bytes || final_hash != active.hash_hex {
                return Err(DbError::InvalidInput(format!(
                    "refusing permanent delete: held file changed right before deletion (expected {}:{}, got {final_sz}:{final_hash})",
                    active.bytes, active.hash_hex
                )));
            }
            Ok(final_hash)
        })();

        let chk_hash = match pre_remove_res {
            Ok(h) => h,
            Err(err) => {
                let _ = self.update_journal_state(
                    journal_id,
                    JournalState::Failed,
                    observed_hash.as_deref(),
                    Some(&err.to_string()),
                );
                return Err(err);
            }
        };

        let now = now_utc_ns()?;
        let mut removed = false;
        let commit_res = (|| -> DbResult<()> {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            ensure_journal_verified_pending_in_tx(&tx, journal_id, None)?;
            ensure_no_pending_journal_for_path(
                &tx,
                &active.storage_id,
                &active.held_path,
                Some(journal_id),
            )?;
            ensure_held_path_not_shadowed_by_live_file(
                &tx,
                active.storage_key,
                &active.storage_id,
                &active.held_path,
            )?;
            if let Some(ref copy) = verified_backup_copy {
                let copy_ok: bool = tx.query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM files
                        WHERE id = ?1 AND storage_key = ?2 AND rel_path = ?3
                          AND content_id = ?4 AND presence = 'present'
                          AND role NOT IN ('deleted', 'trashed', 'quarantined')
                          AND NOT EXISTS (SELECT 1 FROM journal_pending p WHERE p.file_id = files.id)
                     )",
                    params![copy.file_id, copy.storage_key, copy.rel_path, active.content_id],
                    |r| r.get(0),
                )?;
                if !copy_ok {
                    return Err(DbError::InvalidInput(format!(
                        "refusing permanent delete: verified independent copy #{} changed or became pending in catalog",
                        copy.file_id
                    )));
                }
            }
            fs::remove_file(&held_path)?;
            removed = true;

            if let Some(hook) = hooks.after_remove_src_before_db_commit {
                hook(&held_path, &held_path);
            }

            commit_journal_in_tx(&tx, journal_id, Some(&chk_hash), now)?;
            close_retention_event_in_tx(&tx, req.event_id, RetentionOutcome::Deleted, now)?;
            if let Some(cur_aid) = resolve_current_asset_for_content(&tx, active.content_id)? {
                let _ = recompute_asset_metadata_in_tx(&tx, cur_aid, true)?;
            }
            bump_catalog_generation(&tx)?;
            tx.commit()?;
            Ok(())
        })();

        match commit_res {
            Ok(()) => Ok(DeleteRetainedOutcome::Deleted {
                dry_run: false,
                event_id: req.event_id,
                journal_id: Some(journal_id),
            }),
            Err(err) => {
                if removed {
                    record_d9_commit_error_preserving_verified_pending(
                        &self.conn,
                        journal_id,
                        Some(&chk_hash),
                        &err.to_string(),
                    );
                } else {
                    let _ = self.update_journal_state(
                        journal_id,
                        JournalState::Failed,
                        Some(&chk_hash),
                        Some(&err.to_string()),
                    );
                }
                Err(err)
            }
        }
    }
}
