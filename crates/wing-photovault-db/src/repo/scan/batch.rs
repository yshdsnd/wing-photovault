use std::collections::{BTreeSet, HashMap};

use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::Serialize;
use uuid::Uuid;
use wing_photovault_core::model::MediaKind;

use super::runs::validate_scan_run_for_write_in_tx;
use crate::error::{DbError, DbResult};
use crate::model::{JournalEntryInput, UpsertFileInput};
use crate::repo::assets::bump_catalog_generation;
use crate::repo::journal::insert_entry_in_tx;
use crate::repo::metadata::{
    recompute_asset_metadata_in_tx, upsert_content_metadata_in_tx, validate_extracted_metadata,
    OffsetConflict,
};
use crate::repo::retention::ensure_path_not_reserved_by_retained;
use crate::repo::storage::{require_storage_key, validate_safe_rel_path};
use crate::repo::time::now_utc_ns;
use crate::Database;

/// Result of `Database::upsert_scanned_batch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpsertBatchReport {
    pub added: u64,
    pub updated: u64,
    pub replaced: u64,
    pub offset_conflicts: Vec<OffsetConflict>,
    pub new_catalog_generation: i64,
}

fn is_sidecar_input(item: &UpsertFileInput) -> bool {
    item.media_kind == MediaKind::Other
        && matches!(item.format.to_ascii_lowercase().as_str(), "xmp" | "thm")
}

fn create_new_asset_for_content_in_tx(
    tx: &Transaction<'_>,
    content_id: i64,
    now_ns: i64,
) -> DbResult<i64> {
    let public_id = Uuid::now_v7().to_string();
    tx.execute(
        "INSERT INTO assets (public_id, created_at, updated_at) VALUES (?1, ?2, ?2)",
        params![public_id, now_ns],
    )?;
    let asset_id = tx.last_insert_rowid();
    tx.execute(
        "INSERT INTO asset_contents (asset_id, content_id) VALUES (?1, ?2)",
        params![asset_id, content_id],
    )?;
    Ok(asset_id)
}

impl Database {
    // -----------------------------------------------------------------------
    // Upsert Scanned Batch (distinguishes same-path replacement vs copy add)
    // -----------------------------------------------------------------------

    /// Register or update a batch of scanned files in a single transaction.
    ///
    /// - Enforces `contents` hash/size consistency (refuses silent merging on size contradiction).
    /// - Strictly distinguishes **same-path content replacement** (different `content_id` at an
    ///   existing `(storage_key, rel_path)`) from **adding a copy** (new path for an existing
    ///   `content_id`, which reuses the single `asset_contents` owner without creating duplicates).
    /// - Re-selects B2 representative (`chosen`) and updates effective search columns ONLY for
    ///   affected Assets, bumping `catalog_generation` once per transaction.
    pub fn upsert_scanned_batch(
        &self,
        items: &[UpsertFileInput],
        scan_run_id: i64,
    ) -> DbResult<UpsertBatchReport> {
        self.upsert_scanned_batch_with_journal(items, scan_run_id, &[])
    }

    /// Publish backup history and destination rows together, even if SQLite
    /// runs out of space between writing the two sets of records.
    pub fn upsert_scanned_batch_with_journal(
        &self,
        items: &[UpsertFileInput],
        scan_run_id: i64,
        journal: &[JournalEntryInput],
    ) -> DbResult<UpsertBatchReport> {
        if items.is_empty() {
            self.insert_journal_entries_batch(journal)?;
            let gen = self.catalog_generation()?;
            return Ok(UpsertBatchReport {
                added: 0,
                updated: 0,
                replaced: 0,
                offset_conflicts: Vec::new(),
                new_catalog_generation: gen,
            });
        }

        let now = now_utc_ns()?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let (run_sk, _) = validate_scan_run_for_write_in_tx(&tx, scan_run_id)?;

        let mut added = 0u64;
        let mut updated = 0u64;
        let mut replaced = 0u64;
        let mut affected_assets: BTreeSet<i64> = BTreeSet::new();
        let mut storage_key_cache: HashMap<String, i64> = HashMap::new();

        for item in items {
            validate_safe_rel_path(&item.rel_path)?;
            let sk = if let Some(&k) = storage_key_cache.get(&item.storage_id) {
                k
            } else {
                let k = require_storage_key(&tx, &item.storage_id)?;
                storage_key_cache.insert(item.storage_id.clone(), k);
                k
            };
            if sk != run_sk {
                return Err(DbError::InvalidInput(format!(
                    "refusing upsert_scanned_batch: item storage '{}' (storage_key {sk}) does not match scan_run #{scan_run_id} (storage_key {run_sk})",
                    item.storage_id
                )));
            }
            ensure_path_not_reserved_by_retained(&tx, sk, &item.storage_id, &item.rel_path)?;

            // 1. Upsert `contents` (fail closed on byte_size contradiction for same hash).
            let existing_content: Option<(i64, i64)> = tx
                .query_row(
                    "SELECT id, byte_size FROM contents WHERE hash_algo = ?1 AND hash_hex = ?2",
                    params![item.hash_algo.as_str(), item.hash_hex],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let content_id = match existing_content {
                Some((cid, existing_size)) => {
                    if existing_size != item.byte_size as i64 {
                        return Err(DbError::InvalidInput(format!(
                            "content hash size contradiction for {}:{}: existing {} bytes vs scanned {} bytes",
                            item.hash_algo.as_str(),
                            item.hash_hex,
                            existing_size,
                            item.byte_size
                        )));
                    }
                    cid
                }
                None => {
                    tx.execute(
                        "INSERT INTO contents (
                            hash_algo, hash_hex, byte_size, partial_hash, media_kind, format, created_at
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                        params![
                            item.hash_algo.as_str(),
                            item.hash_hex,
                            item.byte_size as i64,
                            item.partial_hash,
                            item.media_kind.as_str(),
                            item.format,
                            now,
                        ],
                    )?;
                    tx.last_insert_rowid()
                }
            };

            // 2. Upsert `content_metadata` if available.
            if let Some(meta) = item.metadata.as_ref() {
                validate_extracted_metadata(content_id, meta)?;
                upsert_content_metadata_in_tx(&tx, content_id, meta, now)?;
            }

            // 3. Determine whether `(storage_key, rel_path)` already exists (replacement vs refresh)
            //    or is a newly discovered path (new asset vs additional copy of existing content).
            struct ExistingFileRow {
                id: i64,
                content_id: Option<i64>,
                asset_id: Option<i64>,
                last_seen_scan_id: Option<i64>,
            }
            let existing_file: Option<ExistingFileRow> = tx
                .query_row(
                    "SELECT id, content_id, asset_id, last_seen_scan_id FROM files
                     WHERE storage_key = ?1 AND rel_path = ?2",
                    params![sk, item.rel_path],
                    |r| {
                        Ok(ExistingFileRow {
                            id: r.get(0)?,
                            content_id: r.get(1)?,
                            asset_id: r.get(2)?,
                            last_seen_scan_id: r.get(3)?,
                        })
                    },
                )
                .optional()?;

            let sidecar = is_sidecar_input(item);

            match existing_file {
                Some(ExistingFileRow {
                    id: file_id,
                    content_id: old_cid,
                    asset_id: old_aid,
                    last_seen_scan_id: prev_scan_id,
                }) => {
                    if let Some(prev) = prev_scan_id {
                        if prev > scan_run_id {
                            return Err(DbError::InvalidInput(format!(
                                "refusing upsert_scanned_batch: file #{file_id} ('{}') was already observed by newer scan_run #{prev} (> #{scan_run_id})",
                                item.rel_path
                            )));
                        }
                    }
                    let is_replacement = old_cid != Some(content_id);
                    if is_replacement {
                        // Refuse replacing content on a file referenced by a pending journal op.
                        let pending: i64 = tx.query_row(
                            "SELECT COUNT(*) FROM journal_pending WHERE file_id = ?1",
                            params![file_id],
                            |r| r.get(0),
                        )?;
                        if pending > 0 {
                            return Err(DbError::InvalidInput(format!(
                                "refusing same-path replacement for file #{file_id} ('{}'): {pending} pending journal operation(s) reference it",
                                item.rel_path
                            )));
                        }
                    }

                    let target_aid = if sidecar {
                        // Sidecars are linked explicitly by `link_sidecar_files`.
                        if is_replacement {
                            None
                        } else {
                            old_aid
                        }
                    } else {
                        let content_owner: Option<i64> = tx
                            .query_row(
                                "SELECT asset_id FROM asset_contents WHERE content_id = ?1",
                                params![content_id],
                                |r| r.get(0),
                            )
                            .optional()?;
                        match content_owner {
                            Some(owner) => Some(owner),
                            None => Some(create_new_asset_for_content_in_tx(&tx, content_id, now)?),
                        }
                    };

                    tx.execute(
                        "UPDATE files
                         SET file_name = ?1,
                             file_stem = ?2,
                             ext = ?3,
                             byte_size = ?4,
                             mtime_ns = ?5,
                             ctime_ns = ?6,
                             content_id = ?7,
                             asset_id = ?8,
                             role = ?9,
                             presence = 'present',
                             last_seen_scan_id = ?10,
                             updated_at = ?11,
                             last_seen_at = ?11,
                             last_verified_at = ?11
                         WHERE id = ?12",
                        params![
                            item.file_name,
                            item.file_stem,
                            item.ext,
                            item.byte_size as i64,
                            item.mtime_ns,
                            item.ctime_ns,
                            content_id,
                            target_aid,
                            item.role.as_str(),
                            scan_run_id,
                            now,
                            file_id,
                        ],
                    )?;

                    if let Some(prev) = old_aid {
                        affected_assets.insert(prev);
                    }
                    if let Some(next) = target_aid {
                        affected_assets.insert(next);
                    }
                    updated += 1;
                    if is_replacement {
                        replaced += 1;
                    }
                }
                None => {
                    let target_aid = if sidecar {
                        None
                    } else {
                        let content_owner: Option<i64> = tx
                            .query_row(
                                "SELECT asset_id FROM asset_contents WHERE content_id = ?1",
                                params![content_id],
                                |r| r.get(0),
                            )
                            .optional()?;
                        match content_owner {
                            Some(owner) => Some(owner),
                            None => Some(create_new_asset_for_content_in_tx(&tx, content_id, now)?),
                        }
                    };

                    tx.execute(
                        "INSERT INTO files (
                            storage_key, rel_path, file_name, file_stem, ext,
                            byte_size, mtime_ns, ctime_ns, content_id, asset_id,
                            role, presence, last_seen_scan_id,
                            created_at, updated_at, last_seen_at, last_verified_at
                         ) VALUES (
                            ?1, ?2, ?3, ?4, ?5,
                            ?6, ?7, ?8, ?9, ?10,
                            ?11, 'present', ?12,
                            ?13, ?13, ?13, ?13
                         )",
                        params![
                            sk,
                            item.rel_path,
                            item.file_name,
                            item.file_stem,
                            item.ext,
                            item.byte_size as i64,
                            item.mtime_ns,
                            item.ctime_ns,
                            content_id,
                            target_aid,
                            item.role.as_str(),
                            scan_run_id,
                            now,
                        ],
                    )?;

                    if let Some(aid) = target_aid {
                        affected_assets.insert(aid);
                    }
                    added += 1;
                }
            }
        }

        let mut offset_conflicts = Vec::new();
        for aid in affected_assets {
            let (_, _, conflict) = recompute_asset_metadata_in_tx(&tx, aid, true)?;
            if let Some(c) = conflict {
                offset_conflicts.push(c);
            }
        }

        for entry in journal {
            insert_entry_in_tx(&tx, entry, now)?;
        }
        let new_gen = bump_catalog_generation(&tx)?;
        tx.commit()?;
        Ok(UpsertBatchReport {
            added,
            updated,
            replaced,
            offset_conflicts,
            new_catalog_generation: new_gen,
        })
    }
}
