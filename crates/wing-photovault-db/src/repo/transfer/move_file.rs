use std::fs;

use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::Serialize;
use wing_photovault_core::model::HashAlgorithm;

use super::source::{check_dst_catalog_conflict, load_source_file_meta};
use super::TransferTestHooks;
use crate::database::Database;
use crate::error::{DbError, DbResult};
use crate::model::{JournalOpType, JournalState};
use crate::repo::assets::bump_catalog_generation;
use crate::repo::file_ops::{
    check_free_space, hash_file_with_algo, is_same_physical_file, make_owned_tmp_name,
    make_tmp_rel_path, publish_tmp_exclusively, split_rel_path_parts, stream_copy_to_tmp,
    ExpectedMount, OwnedTmpFile, PublishOutcome,
};
use crate::repo::journal::{
    commit_journal_in_tx, ensure_journal_verified_pending_in_tx,
    record_commit_error_preserving_verified_pending,
};
use crate::repo::retention::{
    ensure_path_not_reserved_by_retained, ensure_physical_path_not_aliased_to_retained,
    rel_paths_case_eq,
};
use crate::repo::storage::{
    ensure_path_contained_in_root, require_storage_key, validate_safe_rel_path,
    IdentityRequirement, StoragePolicy,
};
use crate::repo::time::now_utc_ns;

/// Request for host-verified tier move of a single cataloged file.
#[derive(Debug, Clone)]
pub struct MoveFileRequest<'a> {
    pub op_group_id: &'a str,
    pub host_id: &'a str,
    pub file_id: i64,
    pub dst_storage_id: &'a str,
    pub dst_rel_path: &'a str,
    pub min_free_bytes: u64,
    /// Optional free-space override (for deterministic testing or caller-supplied probing).
    pub available_bytes_override: Option<u64>,
    pub identity_req: IdentityRequirement,
    pub dry_run: bool,
}

/// Result of a single tier move operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MoveFileOutcome {
    pub dry_run: bool,
    pub asset_id: Option<i64>,
    pub resulting_file_id: i64,
    pub journal_id: Option<i64>,
    pub hash_algo: HashAlgorithm,
    pub hash_hex: String,
    pub byte_size: u64,
}

impl Database {
    /// Safely move a single cataloged file between writable Hot/Warm/Archive storages (`TierMove`).
    ///
    /// - Enforces D3a live mount + volume identity verification on BOTH source and destination
    ///   (`StoragePolicy::TierMove`) before starting, right before copying, after copying, and
    ///   right before removing the source file.
    /// - Refuses `read_only`, `external`, `backup`, `inbox`, `quarantine`, `retired`, offline, or
    ///   mismatched volumes.
    /// - Enforces destination free-space requirement (`file_size + min_free_bytes`).
    /// - Never deletes the source file unless the destination is written, flushed, hash-verified,
    ///   and journaled (`Verified`), and both mounts remain online & verified.
    /// - Preserves `Asset ID`, `public_id`, `content_id`, ratings, and tags.
    /// - `dry_run = true` performs identical live checks with ZERO DB or filesystem writes.
    pub fn move_file(&self, req: &MoveFileRequest<'_>) -> DbResult<MoveFileOutcome> {
        self.move_file_inner(req, &TransferTestHooks::default())
    }

    pub(super) fn move_file_inner(
        &self,
        req: &MoveFileRequest<'_>,
        hooks: &TransferTestHooks<'_>,
    ) -> DbResult<MoveFileOutcome> {
        validate_safe_rel_path(req.dst_rel_path)?;
        let src = load_source_file_meta(&self.conn, req.file_id)?;

        if src.storage_id == req.dst_storage_id
            && rel_paths_case_eq(&src.rel_path, req.dst_rel_path)
        {
            return Err(DbError::InvalidInput(format!(
                "refusing self-move to identical/case-aliased location '{}:{}' -> '{}:{}'",
                src.storage_id, src.rel_path, req.dst_storage_id, req.dst_rel_path
            )));
        }

        // Refuse moving a file whose source path is reserved by an active retained entry (double-registered catalog).
        let src_sk_pre = require_storage_key(&self.conn, &src.storage_id)?;
        ensure_path_not_reserved_by_retained(&self.conn, src_sk_pre, &src.storage_id, &src.rel_path)?;

        // Refuse moving a file referenced by an active pending journal operation.
        let pending_refs: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM journal_pending WHERE file_id = ?1",
            params![src.file_id],
            |r| r.get(0),
        )?;
        if pending_refs > 0 {
            return Err(DbError::InvalidInput(format!(
                "refusing move of file #{}: {pending_refs} pending journal operation(s) reference it",
                src.file_id
            )));
        }

        // 1. Live host-scoped TierMove authorization on BOTH source and destination.
        let src_assess = self.verify_live_for_operation(
            &src.storage_id,
            req.host_id,
            StoragePolicy::TierMove,
            req.identity_req,
            false,
            req.dry_run,
        )?;
        let dst_assess = self.verify_live_for_operation(
            req.dst_storage_id,
            req.host_id,
            StoragePolicy::TierMove,
            req.identity_req,
            false,
            req.dry_run,
        )?;
        let src_root = src_assess.root_path.ok_or_else(|| {
            DbError::InvalidInput(format!(
                "verified source storage '{}' has no mount root on host '{}'",
                src.storage_id, req.host_id
            ))
        })?;
        let dst_root = dst_assess.root_path.ok_or_else(|| {
            DbError::InvalidInput(format!(
                "verified destination storage '{}' has no mount root on host '{}'",
                req.dst_storage_id, req.host_id
            ))
        })?;
        let dst_sk = dst_assess.storage.storage_key;
        let src_expected = ExpectedMount {
            storage_id: src.storage_id.clone(),
            root_path: src_root.clone(),
            expected_volume_id: src_assess.storage.volume_id.clone(),
        };
        let dst_expected = ExpectedMount {
            storage_id: req.dst_storage_id.to_string(),
            root_path: dst_root.clone(),
            expected_volume_id: dst_assess.storage.volume_id.clone(),
        };

        // 2. Verify source file is contained in approved root (no symlinks/junctions) and matches catalog.
        let src_path = ensure_path_contained_in_root(&src_root, &src.rel_path, true)?;
        ensure_physical_path_not_aliased_to_retained(
            &self.conn,
            src_assess.storage.storage_key,
            &src.storage_id,
            &src_root,
            &src_path,
        )?;
        let (actual_src_size, actual_src_hash) = hash_file_with_algo(&src_path, src.hash_algo)?;
        if actual_src_size != src.byte_size || actual_src_hash != src.hash_hex {
            return Err(DbError::InvalidInput(format!(
                "refusing move of file #{}: source content on disk ({}:{}) differs from catalog ({}:{})",
                src.file_id, actual_src_size, actual_src_hash, src.byte_size, src.hash_hex
            )));
        }

        // 3. Check catalog destination conflict, path containment, same-physical-file aliasing, and existing path.
        check_dst_catalog_conflict(
            &self.conn,
            dst_sk,
            req.dst_storage_id,
            req.dst_rel_path,
            src.content_id,
            Some(src.file_id),
        )?;
        let dst_path = ensure_path_contained_in_root(&dst_root, req.dst_rel_path, false)?;
        ensure_physical_path_not_aliased_to_retained(
            &self.conn,
            dst_sk,
            req.dst_storage_id,
            &dst_root,
            &dst_path,
        )?;
        if is_same_physical_file(&src_path, &dst_path)? {
            return Err(DbError::InvalidInput(format!(
                "refusing self-move: source '{}' and destination '{}' refer to the same physical file",
                src_path.display(),
                dst_path.display()
            )));
        }
        let mut dst_already_identical = false;
        if dst_path.try_exists()? {
            let (dst_size, dst_hash) = hash_file_with_algo(&dst_path, src.hash_algo)?;
            if dst_size != src.byte_size || dst_hash != src.hash_hex {
                return Err(DbError::InvalidInput(format!(
                    "refusing to overwrite differing content at '{}' (src {}:{}, dst {}:{})",
                    dst_path.display(),
                    src.byte_size,
                    src.hash_hex,
                    dst_size,
                    dst_hash
                )));
            }
            dst_already_identical = true;
        }

        // 4. Enforce free-space requirement BEFORE mkdir/copy (also enforced in dry_run!).
        if !dst_already_identical {
            check_free_space(
                &dst_root,
                req.dst_storage_id,
                src.byte_size,
                req.min_free_bytes,
                req.available_bytes_override,
            )?;
        }

        if req.dry_run {
            return Ok(MoveFileOutcome {
                dry_run: true,
                asset_id: src.asset_id,
                resulting_file_id: src.file_id,
                journal_id: None,
                hash_algo: src.hash_algo,
                hash_hex: src.hash_hex,
                byte_size: src.byte_size,
            });
        }

        // 5. Record Journal Planned (`journal_history` + `journal_pending`).
        let journal_id = self.insert_journal_entry(&src.planned_journal_entry(
            req.op_group_id,
            JournalOpType::Move,
            req.host_id,
            req.dst_storage_id,
            req.dst_rel_path,
        ))?;

        if let Some(hook) = hooks.after_planned {
            hook(&src_root, &dst_root);
        }

        // 6. Re-verify live mounts & path containment right before mkdir/copy -> flush -> verify -> publish.
        let mut observed_actual_hash: Option<String> = None;
        let mut active_tmp: Option<OwnedTmpFile> = None;
        let copy_and_verify_res = (|| -> DbResult<()> {
            self.reverify_expected_mount_live(
                &src_expected,
                req.host_id,
                StoragePolicy::TierMove,
                req.identity_req,
                false,
                false,
            )?;
            self.reverify_expected_mount_live(
                &dst_expected,
                req.host_id,
                StoragePolicy::TierMove,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&src_root, &src.rel_path, true)?;
            ensure_path_contained_in_root(&dst_root, req.dst_rel_path, false)?;

            if let Some(parent) = dst_path.parent() {
                fs::create_dir_all(parent)?;
            }
            ensure_path_contained_in_root(&dst_root, req.dst_rel_path, false)?;

            if !dst_path.try_exists()? {
                let tmp_name = make_owned_tmp_name(journal_id);
                let tmp_rel_path = make_tmp_rel_path(req.dst_rel_path, &tmp_name);
                let tmp_path = ensure_path_contained_in_root(&dst_root, &tmp_rel_path, false)?;
                let copy_out =
                    stream_copy_to_tmp(&src_path, &tmp_path, hooks.force_tmp_identity_none);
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

                // Re-verify destination mount & volume identity before verifying tmp file.
                self.reverify_expected_mount_live(
                    &dst_expected,
                    req.host_id,
                    StoragePolicy::TierMove,
                    req.identity_req,
                    false,
                    false,
                )?;
                ensure_path_contained_in_root(&dst_root, &tmp_rel_path, true)?;

                let (ver_size, ver_hash) = hash_file_with_algo(&tmp_path, src.hash_algo)?;
                observed_actual_hash = Some(ver_hash.clone());
                if ver_size != src.byte_size || ver_hash != src.hash_hex {
                    return Err(DbError::InvalidInput(format!(
                        "move verification hash mismatch (source preserved): expected {}:{}, got {}:{}",
                        src.byte_size, src.hash_hex, ver_size, ver_hash
                    )));
                }

                if let Some(hook) = hooks.after_verify_before_publish {
                    hook(&tmp_path, &dst_path);
                }

                // Re-verify destination mount & volume identity RIGHT BEFORE publish!
                self.reverify_expected_mount_live(
                    &dst_expected,
                    req.host_id,
                    StoragePolicy::TierMove,
                    req.identity_req,
                    false,
                    false,
                )?;
                ensure_path_contained_in_root(&dst_root, req.dst_rel_path, false)?;
                ensure_path_contained_in_root(&dst_root, &tmp_rel_path, true)?;
                ensure_path_contained_in_root(&src_root, &src.rel_path, true)?;

                // Publish atomically WITHOUT ever overwriting an existing destination.
                let Some(tmp_for_pub) = active_tmp.clone() else {
                    return Err(DbError::InvalidInput(format!(
                        "refusing to publish '{}': missing active owned temporary file record",
                        dst_path.display()
                    )));
                };
                match publish_tmp_exclusively(&tmp_for_pub, &dst_path)? {
                    PublishOutcome::Published => {
                        active_tmp = None;
                    }
                    PublishOutcome::AlreadyExists => {
                        active_tmp = None;
                        if is_same_physical_file(&src_path, &dst_path)? {
                            return Err(DbError::InvalidInput(format!(
                                "refusing move: concurrently appeared destination '{}' is the same physical file as source '{}'",
                                dst_path.display(),
                                src_path.display()
                            )));
                        }
                        let (dst_size, dst_hash) = hash_file_with_algo(&dst_path, src.hash_algo)?;
                        observed_actual_hash = Some(dst_hash.clone());
                        if dst_size != src.byte_size || dst_hash != src.hash_hex {
                            return Err(DbError::InvalidInput(format!(
                                "refusing to overwrite concurrently appeared differing content at '{}' (source preserved): expected {}:{}, got {}:{}",
                                dst_path.display(),
                                src.byte_size,
                                src.hash_hex,
                                dst_size,
                                dst_hash
                            )));
                        }
                    }
                }
                ensure_path_contained_in_root(&dst_root, req.dst_rel_path, true)?;
                if is_same_physical_file(&src_path, &dst_path)? {
                    return Err(DbError::InvalidInput(format!(
                        "refusing move: published destination '{}' is the same physical file as source '{}'",
                        dst_path.display(),
                        src_path.display()
                    )));
                }
                let (pub_dst_size, pub_dst_hash) =
                    hash_file_with_algo(&dst_path, src.hash_algo)?;
                observed_actual_hash = Some(pub_dst_hash.clone());
                if pub_dst_size != src.byte_size || pub_dst_hash != src.hash_hex {
                    return Err(DbError::InvalidInput(format!(
                        "move published destination verification hash mismatch (source preserved): expected {}:{}, got {}:{}",
                        src.byte_size, src.hash_hex, pub_dst_size, pub_dst_hash
                    )));
                }
            } else {
                ensure_path_contained_in_root(&dst_root, req.dst_rel_path, true)?;
                if is_same_physical_file(&src_path, &dst_path)? {
                    return Err(DbError::InvalidInput(format!(
                        "refusing move: destination '{}' is the same physical file as source '{}'",
                        dst_path.display(),
                        src_path.display()
                    )));
                }
                let (dst_size, dst_hash) = hash_file_with_algo(&dst_path, src.hash_algo)?;
                observed_actual_hash = Some(dst_hash.clone());
                if dst_size != src.byte_size || dst_hash != src.hash_hex {
                    return Err(DbError::InvalidInput(format!(
                        "refusing to overwrite differing content at '{}' (source preserved): expected {}:{}, got {}:{}",
                        dst_path.display(),
                        src.byte_size,
                        src.hash_hex,
                        dst_size,
                        dst_hash
                    )));
                }
            }

            // Re-verify destination mount & volume identity RIGHT BEFORE transitioning to Verified!
            self.reverify_expected_mount_live(
                &dst_expected,
                req.host_id,
                StoragePolicy::TierMove,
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
                hook(&src_root, &dst_root);
            }

            // 7. Re-verify BOTH expected mounts/roots/volumes, path containment, distinct physical
            //    files, and source/destination integrity right before acquiring the commit lock
            //    and removing source!
            self.reverify_expected_mount_live(
                &dst_expected,
                req.host_id,
                StoragePolicy::TierMove,
                req.identity_req,
                false,
                false,
            )?;
            self.reverify_expected_mount_live(
                &src_expected,
                req.host_id,
                StoragePolicy::TierMove,
                req.identity_req,
                false,
                false,
            )?;
            ensure_path_contained_in_root(&dst_root, req.dst_rel_path, true)?;
            ensure_path_contained_in_root(&src_root, &src.rel_path, true)?;
            if is_same_physical_file(&src_path, &dst_path)? {
                return Err(DbError::InvalidInput(format!(
                    "refusing source removal: source '{}' and destination '{}' refer to the same physical file",
                    src_path.display(),
                    dst_path.display()
                )));
            }
            let (final_dst_size, final_dst_hash) = hash_file_with_algo(&dst_path, src.hash_algo)?;
            observed_actual_hash = Some(final_dst_hash.clone());
            if final_dst_size != src.byte_size || final_dst_hash != src.hash_hex {
                return Err(DbError::InvalidInput(format!(
                    "refusing source removal: destination verification failed right before removal (expected {}:{}, got {}:{})",
                    src.byte_size, src.hash_hex, final_dst_size, final_dst_hash
                )));
            }
            let (final_src_size, final_src_hash) = hash_file_with_algo(&src_path, src.hash_algo)?;
            if final_src_size != src.byte_size || final_src_hash != src.hash_hex {
                return Err(DbError::InvalidInput(format!(
                    "refusing source removal: source file was modified externally during move (expected {}:{}, got {}:{})",
                    src.byte_size, src.hash_hex, final_src_size, final_src_hash
                )));
            }
            Ok(())
        })();

        if let Err(err) = copy_and_verify_res {
            let mut err_msg = err.to_string();
            if let Some(ref tmp) = active_tmp {
                if let Some(cleanup_note) = self.safe_cleanup_owned_tmp(
                    &dst_expected,
                    req.host_id,
                    StoragePolicy::TierMove,
                    req.identity_req,
                    false,
                    tmp,
                ) {
                    err_msg = format!("{err_msg}; {cleanup_note}");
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

        // 8. Under a single IMMEDIATE write transaction (preventing any concurrent terminal
        //    transition or catalog conflict from intervening), confirm journal ownership
        //    (`verified` + `journal_pending`), remove source, transition journal via D10a rules
        //    (including same-content auto-resolve), and update `files` atomically.
        let now = now_utc_ns()?;
        let (file_name, file_stem, ext) = split_rel_path_parts(req.dst_rel_path);
        let mut src_removed = false;
        let commit_res = (|| -> DbResult<i64> {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            ensure_journal_verified_pending_in_tx(&tx, journal_id, Some(src.file_id))?;
            ensure_path_not_reserved_by_retained(
                &tx,
                src_assess.storage.storage_key,
                &src.storage_id,
                &src.rel_path,
            )?;
            ensure_path_not_reserved_by_retained(&tx, dst_sk, req.dst_storage_id, req.dst_rel_path)?;
            check_dst_catalog_conflict(
                &tx,
                dst_sk,
                req.dst_storage_id,
                req.dst_rel_path,
                src.content_id,
                Some(src.file_id),
            )?;

            // Destination is written, flushed, verified, and journaled (`Verified`) and we hold
            // the write lock with verified pending ownership 窶・now safe to remove source.
            fs::remove_file(&src_path)?;
            src_removed = true;

            if let Some(hook) = hooks.after_remove_src_before_db_commit {
                hook(&src_root, &dst_root);
            }

            // Transition journal to Committed & remove journal_pending FIRST in the same tx so
            // if we delete the old `files` row (when destination already had a catalog row for
            // the same content), FK is satisfied while enforcing full D10a rules + auto-resolve.
            commit_journal_in_tx(&tx, journal_id, observed_actual_hash.as_deref(), now)?;

            let existing_dst: Option<(i64, Option<i64>)> = tx
                .query_row(
                    "SELECT id, content_id FROM files
                     WHERE storage_key = ?1 AND rel_path = ?2 AND id != ?3",
                    params![dst_sk, req.dst_rel_path, src.file_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;

            let resulting_file_id = match existing_dst {
                Some((dst_fid, Some(cid))) if cid == src.content_id => {
                    tx.execute(
                        "UPDATE files
                         SET asset_id = ?1,
                             presence = 'present',
                             updated_at = ?2,
                             last_seen_at = ?2,
                             last_verified_at = ?2
                         WHERE id = ?3",
                        params![src.asset_id, now, dst_fid],
                    )?;
                    tx.execute("DELETE FROM files WHERE id = ?1", params![src.file_id])?;
                    dst_fid
                }
                Some((dst_fid, other_cid)) => {
                    return Err(DbError::InvalidInput(format!(
                        "refusing move DB commit: destination '{}:{}' (file #{dst_fid}) references differing content_id {:?}",
                        req.dst_storage_id, req.dst_rel_path, other_cid
                    )));
                }
                None => {
                    tx.execute(
                        "UPDATE files
                         SET storage_key = ?1,
                             rel_path = ?2,
                             file_name = ?3,
                             file_stem = ?4,
                             ext = ?5,
                             presence = 'present',
                             updated_at = ?6,
                             last_seen_at = ?6,
                             last_verified_at = ?6
                         WHERE id = ?7",
                        params![
                            dst_sk,
                            req.dst_rel_path,
                            file_name,
                            file_stem,
                            ext,
                            now,
                            src.file_id
                        ],
                    )?;
                    src.file_id
                }
            };

            bump_catalog_generation(&tx)?;
            tx.commit()?;
            Ok(resulting_file_id)
        })();

        match commit_res {
            Ok(resulting_file_id) => Ok(MoveFileOutcome {
                dry_run: false,
                asset_id: src.asset_id,
                resulting_file_id,
                journal_id: Some(journal_id),
                hash_algo: src.hash_algo,
                hash_hex: src.hash_hex,
                byte_size: src.byte_size,
            }),
            Err(err) => {
                if src_removed {
                    // Source has ALREADY been removed after verified copy; MUST keep journal in
                    // `verified` state with its live `journal_pending` reference intact so D10b
                    // recovery and D11b migration gates continue tracking this incomplete move!
                    record_commit_error_preserving_verified_pending(
                        &self.conn,
                        journal_id,
                        observed_actual_hash.as_deref(),
                        &err.to_string(),
                    );
                } else {
                    // Failed BEFORE removing source (e.g., concurrent terminal transition or DB
                    // conflict): attempt Failed transition (no-op if already terminal).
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
