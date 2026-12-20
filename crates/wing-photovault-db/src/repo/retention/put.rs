use std::fs;

use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};

use super::guards::{
    count_other_present_copies, ensure_no_pending_journal_for_path,
    ensure_path_not_reserved_by_retained, ensure_physical_path_not_aliased_to_retained,
    ensure_retention_dest_unreserved, rel_paths_case_eq,
};
use super::history::{
    encode_d9_recovery_meta, insert_retention_and_entity_in_tx,
    record_d9_commit_error_preserving_verified_pending, resolve_current_asset_for_content,
};
use super::types::{PutToRetentionOutcome, PutToRetentionRequest, RetentionKind};
use super::RetentionTestHooks;
use crate::error::{DbError, DbResult};
use crate::model::{JournalEntryInput, JournalOpType, JournalState};
use crate::repo::assets::bump_catalog_generation;
use crate::repo::file_ops::{
    check_free_space, hash_file_with_algo, is_same_physical_file, make_owned_tmp_name,
    make_tmp_rel_path, parse_hash_algo, publish_tmp_exclusively, stream_copy_to_tmp, ExpectedMount,
    OwnedTmpFile, PublishOutcome,
};
use crate::repo::journal::{
    commit_journal_in_tx, ensure_journal_verified_pending_in_tx,
};
use crate::repo::metadata::recompute_asset_metadata_in_tx;
use crate::repo::storage::{
    ensure_path_contained_in_root, validate_safe_rel_path, StoragePolicy,
};
use crate::repo::time::now_utc_ns;
use crate::Database;

impl Database {
    /// Safely move a cataloged file into Trash or Quarantine on its own managed storage,
    /// recording an immutable `retention_history` snapshot and a single `retained` row with
    /// initial `observation = 'unknown'`.
    pub fn put_to_retention(
        &self,
        req: &PutToRetentionRequest<'_>,
    ) -> DbResult<PutToRetentionOutcome> {
        self.put_to_retention_inner(req, &RetentionTestHooks::default())
    }

    pub(super) fn put_to_retention_inner(
        &self,
        req: &PutToRetentionRequest<'_>,
        hooks: &RetentionTestHooks<'_>,
    ) -> DbResult<PutToRetentionOutcome> {
        validate_safe_rel_path(req.held_rel_path)?;
        if req.kind == RetentionKind::Quarantine && req.expires_ns.is_some() {
            return Err(DbError::InvalidInput(
                "quarantine retention must not set expires_ns".into(),
            ));
        }

        struct PutSourceRow {
            storage_key: i64,
            storage_id: String,
            rel_path: String,
            role: String,
            presence: String,
            byte_size_raw: i64,
            content_id_opt: Option<i64>,
            asset_id: Option<i64>,
            algo_opt: Option<String>,
            hash_opt: Option<String>,
        }
        let src_row: Option<PutSourceRow> = self
            .conn
            .query_row(
                "SELECT f.storage_key, s.id, f.rel_path, f.role, f.presence,
                        f.byte_size, f.content_id, f.asset_id, c.hash_algo, c.hash_hex
                 FROM files f
                 JOIN storage_config s ON s.storage_key = f.storage_key
                 LEFT JOIN contents c ON c.id = f.content_id
                 WHERE f.id = ?1",
                params![req.file_id],
                |r| {
                    Ok(PutSourceRow {
                        storage_key: r.get(0)?,
                        storage_id: r.get(1)?,
                        rel_path: r.get(2)?,
                        role: r.get(3)?,
                        presence: r.get(4)?,
                        byte_size_raw: r.get(5)?,
                        content_id_opt: r.get(6)?,
                        asset_id: r.get(7)?,
                        algo_opt: r.get(8)?,
                        hash_opt: r.get(9)?,
                    })
                },
            )
            .optional()?;
        let Some(PutSourceRow {
            storage_key: src_sk,
            storage_id: src_storage_id,
            rel_path: src_rel_path,
            role: src_role,
            presence: src_presence,
            byte_size_raw: src_byte_size_raw,
            content_id_opt: src_content_id_opt,
            asset_id: src_asset_id,
            algo_opt: src_algo_opt,
            hash_opt: src_hash_opt,
        }) = src_row
        else {
            return Err(DbError::InvalidInput(format!(
                "unknown file_id #{}",
                req.file_id
            )));
        };
        validate_safe_rel_path(&src_rel_path)?;
        if src_presence != "present" {
            return Err(DbError::InvalidInput(format!(
                "refusing retention of file #{}: presence is '{src_presence}', expected 'present'",
                req.file_id
            )));
        }
        if matches!(src_role.as_str(), "deleted" | "trashed" | "quarantined") {
            return Err(DbError::InvalidInput(format!(
                "refusing retention of file #{}: ineligible role '{src_role}'",
                req.file_id
            )));
        }
        let Some(content_id) = src_content_id_opt else {
            return Err(DbError::InvalidInput(format!(
                "refusing retention of file #{}: missing content_id",
                req.file_id
            )));
        };
        let (Some(algo_str), Some(hash_hex)) = (src_algo_opt, src_hash_opt) else {
            return Err(DbError::InvalidInput(format!(
                "refusing retention of file #{}: missing recorded content hash",
                req.file_id
            )));
        };
        let hash_algo = parse_hash_algo(&algo_str);
        let byte_size = src_byte_size_raw.max(0) as u64;

        if rel_paths_case_eq(&src_rel_path, req.held_rel_path) {
            return Err(DbError::InvalidInput(format!(
                "refusing retention: held_rel_path '{}' collides with source rel_path '{src_rel_path}'",
                req.held_rel_path
            )));
        }

        // Refuse if source path itself is already reserved by an active retained entry (double-registered catalog).
        ensure_path_not_reserved_by_retained(&self.conn, src_sk, &src_storage_id, &src_rel_path)?;

        // Refuse if active pending journal references this file.
        let pending_refs: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM journal_pending WHERE file_id = ?1",
            params![req.file_id],
            |r| r.get(0),
        )?;
        if pending_refs > 0 {
            return Err(DbError::InvalidInput(format!(
                "refusing retention of file #{}: {pending_refs} pending journal operation(s) reference it",
                req.file_id
            )));
        }

        ensure_no_pending_journal_for_path(&self.conn, &src_storage_id, &src_rel_path, None)?;
        ensure_no_pending_journal_for_path(&self.conn, &src_storage_id, req.held_rel_path, None)?;

        // Refuse duplicate path in EITHER `retained` OR `files` (case-insensitively).
        ensure_retention_dest_unreserved(&self.conn, src_sk, &src_storage_id, req.held_rel_path)?;

        // Live authorization (ManagedWrite protects read_only, external, backup, retired, offline, mismatch).
        let assess = self.verify_live_for_operation(
            &src_storage_id,
            req.host_id,
            StoragePolicy::ManagedWrite,
            req.identity_req,
            false,
            req.dry_run,
        )?;
        let root = assess.root_path.ok_or_else(|| {
            DbError::InvalidInput(format!(
                "verified storage '{src_storage_id}' has no mount root on host '{}'",
                req.host_id
            ))
        })?;
        let expected_mount = ExpectedMount {
            storage_id: src_storage_id.clone(),
            root_path: root.clone(),
            expected_volume_id: assess.storage.volume_id.clone(),
        };

        let src_path = ensure_path_contained_in_root(&root, &src_rel_path, true)?;
        let held_path = ensure_path_contained_in_root(&root, req.held_rel_path, false)?;
        ensure_physical_path_not_aliased_to_retained(
            &self.conn,
            src_sk,
            &src_storage_id,
            &root,
            &src_path,
        )?;
        ensure_physical_path_not_aliased_to_retained(
            &self.conn,
            src_sk,
            &src_storage_id,
            &root,
            &held_path,
        )?;
        if is_same_physical_file(&src_path, &held_path)? {
            return Err(DbError::InvalidInput(format!(
                "refusing retention: held path '{}' refers to the same physical file as source",
                held_path.display()
            )));
        }
        if held_path.try_exists()? {
            return Err(DbError::InvalidInput(format!(
                "refusing retention: held destination '{}' already exists on disk",
                held_path.display()
            )));
        }

        let (actual_sz, actual_hash) = hash_file_with_algo(&src_path, hash_algo)?;
        if actual_sz != byte_size || actual_hash != hash_hex {
            return Err(DbError::InvalidInput(format!(
                "refusing retention of file #{}: source content on disk ({actual_sz}:{actual_hash}) differs from catalog ({byte_size}:{hash_hex})",
                req.file_id
            )));
        }

        check_free_space(
            &root,
            &src_storage_id,
            byte_size,
            req.min_free_bytes,
            req.available_bytes_override,
        )?;

        let other_copies = count_other_present_copies(&self.conn, content_id, Some(req.file_id))?;
        let last_copy = match req.kind {
            RetentionKind::Trash => Some(other_copies == 0),
            RetentionKind::Quarantine => None,
        };

        if req.dry_run {
            return Ok(PutToRetentionOutcome {
                dry_run: true,
                event_id: None,
                legacy_id: None,
                journal_id: None,
                last_copy,
            });
        }

        let op_type = match req.kind {
            RetentionKind::Trash => JournalOpType::TrashPut,
            RetentionKind::Quarantine => JournalOpType::Quarantine,
        };
        let recovery_meta = encode_d9_recovery_meta(&serde_json::json!({
            "op": op_type.as_str(),
            "kind": req.kind.as_str(),
            "file_id": req.file_id,
            "reason": req.reason,
            "expires_ns": req.expires_ns,
            "restore_role": src_role,
        }));
        let journal_id = self.insert_journal_entry(&JournalEntryInput {
            op_group_id: req.op_group_id.to_string(),
            op_type,
            state: JournalState::Planned,
            host_id: Some(req.host_id.to_string()),
            asset_id: src_asset_id,
            file_id: Some(req.file_id),
            src_storage_id: Some(src_storage_id.clone()),
            src_rel_path: Some(src_rel_path.clone()),
            dst_storage_id: Some(src_storage_id.clone()),
            dst_rel_path: Some(req.held_rel_path.to_string()),
            expected_algo: Some(hash_algo.as_str().to_string()),
            expected_hash: Some(hash_hex.clone()),
            actual_hash: None,
            byte_size: Some(byte_size as i64),
            error_message: Some(recovery_meta),
        })?;

        if let Some(hook) = hooks.after_planned {
            hook(&root, &held_path);
        }

        let mut observed_actual_hash: Option<String> = None;
        let mut active_tmp: Option<OwnedTmpFile> = None;
        let copy_and_verify_res = (|| -> DbResult<()> {
            self.reverify_expected_mount_live(
                &expected_mount,
                req.host_id,
                StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&root, &src_rel_path, true)?;
            ensure_path_contained_in_root(&root, req.held_rel_path, false)?;
            if let Some(parent) = held_path.parent() {
                fs::create_dir_all(parent)?;
            }
            ensure_path_contained_in_root(&root, req.held_rel_path, false)?;

            let tmp_name = make_owned_tmp_name(journal_id);
            let tmp_rel_path = make_tmp_rel_path(req.held_rel_path, &tmp_name);
            let tmp_path = ensure_path_contained_in_root(&root, &tmp_rel_path, false)?;
            let copy_out = stream_copy_to_tmp(&src_path, &tmp_path, hooks.force_tmp_identity_none);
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

            let (ver_sz, ver_hash) = hash_file_with_algo(&tmp_path, hash_algo)?;
            observed_actual_hash = Some(ver_hash.clone());
            if ver_sz != byte_size || ver_hash != hash_hex {
                return Err(DbError::InvalidInput(format!(
                    "retention copy verification hash mismatch: expected {byte_size}:{hash_hex}, got {ver_sz}:{ver_hash}"
                )));
            }

            if let Some(hook) = hooks.after_verify_before_publish {
                hook(&tmp_path, &held_path);
            }

            self.reverify_expected_mount_live(
                &expected_mount,
                req.host_id,
                StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&root, req.held_rel_path, false)?;
            ensure_path_contained_in_root(&root, &tmp_rel_path, true)?;

            let Some(tmp_for_pub) = active_tmp.clone() else {
                return Err(DbError::InvalidInput(format!(
                    "refusing to publish '{}': missing owned temporary file record",
                    held_path.display()
                )));
            };
            match publish_tmp_exclusively(&tmp_for_pub, &held_path)? {
                PublishOutcome::Published => {
                    active_tmp = None;
                }
                PublishOutcome::AlreadyExists => {
                    active_tmp = None;
                    return Err(DbError::InvalidInput(format!(
                        "refusing retention: held path '{}' appeared concurrently on disk",
                        held_path.display()
                    )));
                }
            }

            if let Some(hook) = hooks.after_publish_before_verified {
                hook(&src_path, &held_path);
            }

            ensure_path_contained_in_root(&root, req.held_rel_path, true)?;
            if is_same_physical_file(&src_path, &held_path)? {
                return Err(DbError::InvalidInput(format!(
                    "refusing retention: published held path '{}' is the same physical file as source",
                    held_path.display()
                )));
            }
            let (pub_sz, pub_hash) = hash_file_with_algo(&held_path, hash_algo)?;
            observed_actual_hash = Some(pub_hash.clone());
            if pub_sz != byte_size || pub_hash != hash_hex {
                return Err(DbError::InvalidInput(format!(
                    "retention published file hash mismatch: expected {byte_size}:{hash_hex}, got {pub_sz}:{pub_hash}"
                )));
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
                hook(&src_path, &held_path);
            }

            self.reverify_expected_mount_live(
                &expected_mount,
                req.host_id,
                StoragePolicy::ManagedWrite,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&root, req.held_rel_path, true)?;
            ensure_path_contained_in_root(&root, &src_rel_path, true)?;
            if is_same_physical_file(&src_path, &held_path)? {
                return Err(DbError::InvalidInput(
                    "refusing source removal: source and held path refer to same physical file"
                        .into(),
                ));
            }
            let (chk_held_sz, chk_held_hash) = hash_file_with_algo(&held_path, hash_algo)?;
            if chk_held_sz != byte_size || chk_held_hash != hash_hex {
                return Err(DbError::InvalidInput(
                    "refusing source removal: held copy changed before source removal".into(),
                ));
            }
            let (chk_src_sz, chk_src_hash) = hash_file_with_algo(&src_path, hash_algo)?;
            if chk_src_sz != byte_size || chk_src_hash != hash_hex {
                return Err(DbError::InvalidInput(
                    "refusing source removal: source file modified externally before removal"
                        .into(),
                ));
            }
            Ok(())
        })();

        if let Err(err) = copy_and_verify_res {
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
        let mut src_removed = false;
        let commit_res = (|| -> DbResult<(i64, i64)> {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            ensure_journal_verified_pending_in_tx(&tx, journal_id, Some(req.file_id))?;
            ensure_path_not_reserved_by_retained(&tx, src_sk, &src_storage_id, &src_rel_path)?;
            ensure_retention_dest_unreserved(&tx, src_sk, &src_storage_id, req.held_rel_path)?;

            let still_live: bool = tx.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM files
                    WHERE id = ?1 AND storage_key = ?2 AND rel_path = ?3
                      AND content_id = ?4 AND presence = 'present' AND role = ?5
                 )",
                params![req.file_id, src_sk, src_rel_path, content_id, src_role],
                |r| r.get(0),
            )?;
            if !still_live {
                return Err(DbError::InvalidInput(format!(
                    "refusing retention commit: source file #{} changed concurrently in catalog",
                    req.file_id
                )));
            }

            fs::remove_file(&src_path)?;
            src_removed = true;

            if let Some(hook) = hooks.after_remove_src_before_db_commit {
                hook(&src_path, &held_path);
            }

            commit_journal_in_tx(&tx, journal_id, observed_actual_hash.as_deref(), now)?;

            let (event_id, legacy_id) = insert_retention_and_entity_in_tx(
                &tx,
                req.kind,
                Some(req.file_id),
                src_asset_id,
                content_id,
                src_sk,
                &src_storage_id,
                &src_rel_path,
                &src_role,
                req.held_rel_path,
                hash_algo,
                &hash_hex,
                byte_size,
                req.reason,
                last_copy,
                now,
                req.expires_ns,
                &src_role,
            )?;

            let updated_file = tx.execute(
                "UPDATE files
                 SET role = ?1, presence = 'missing', updated_at = ?2
                 WHERE id = ?3 AND storage_key = ?4 AND rel_path = ?5 AND content_id = ?6",
                params![
                    req.kind.placeholder_file_role(),
                    now,
                    req.file_id,
                    src_sk,
                    src_rel_path,
                    content_id
                ],
            )?;
            if updated_file != 1 {
                return Err(DbError::InvalidInput(format!(
                    "retention placeholder update affected {updated_file} row(s) for file #{}",
                    req.file_id
                )));
            }

            if let Some(cur_aid) = resolve_current_asset_for_content(&tx, content_id)? {
                let _ = recompute_asset_metadata_in_tx(&tx, cur_aid, true)?;
            }
            bump_catalog_generation(&tx)?;
            tx.commit()?;
            Ok((event_id, legacy_id))
        })();

        match commit_res {
            Ok((event_id, legacy_id)) => Ok(PutToRetentionOutcome {
                dry_run: false,
                event_id: Some(event_id),
                legacy_id: Some(legacy_id),
                journal_id: Some(journal_id),
                last_copy,
            }),
            Err(err) => {
                if src_removed {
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
