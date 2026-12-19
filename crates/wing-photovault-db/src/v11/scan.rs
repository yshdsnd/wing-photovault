//! D7: Schema v11 scan, import, ingest, RAW+JPEG pairing, and sidecar/companion linking.
//!
//! Design contract: `docs/development/schema-v11.md` §D7・D8, `docs/development/benchmarks/b1-asset-contents.md`,
//! `docs/development/benchmarks/b2-exif.md`, and `crates/wing-photovault-db/src/repo/scan.rs`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;

use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::Serialize;
use uuid::Uuid;
use wing_photovault_core::hashing::hash_file;
use wing_photovault_core::model::{sidecar_parent_stem, FileRole, HashAlgorithm, MediaKind};

use crate::error::{DbError, DbResult};
use crate::model::{
    ExistingFileSig, JournalEntryInput, JournalOpType, JournalState, PairReport, ScanRunSummary,
    SidecarConflict, SidecarLinkReport, UpsertFileInput,
};
use crate::v11::assets::bump_v11_catalog_generation;
use crate::v11::metadata::{
    recompute_asset_metadata_in_tx, validate_extracted_metadata, OffsetConflict,
};
use crate::v11::retention::{
    ensure_path_not_reserved_by_retained, ensure_physical_path_not_aliased_to_retained,
};
use crate::v11::storage::{validate_safe_rel_path, IdentityRequirement, V11StoragePolicy};
use crate::v11::time::now_utc_ns;
use crate::v11::V11Database;

/// Result of `V11Database::upsert_scanned_batch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpsertBatchReport {
    pub added: u64,
    pub updated: u64,
    pub replaced: u64,
    pub offset_conflicts: Vec<OffsetConflict>,
    pub new_catalog_generation: i64,
}

/// Request for safely ingesting a source file into a managed v11 destination storage.
///
/// The actual write root is ALWAYS resolved from the live-probed `storage_mounts` row for
/// `(dst_storage_id, host_id)` via D3a's `verify_live_for_operation`. If `expected_dst_root`
/// is provided, it must canonicalize to the exact same mount root (Fail Closed).
#[derive(Debug, Clone)]
pub struct IngestFileRequest<'a> {
    pub op_group_id: &'a str,
    pub host_id: &'a str,
    pub dst_storage_id: &'a str,
    pub expected_dst_root: Option<&'a Path>,
    pub dst_rel_path: &'a str,
    pub src_path: &'a Path,
    pub scan_run_id: i64,
    pub media_kind: MediaKind,
    pub format: &'a str,
    pub metadata: Option<wing_photovault_core::model::ExtractedMetadata>,
    pub identity_req: IdentityRequirement,
    pub dry_run: bool,
}

/// Outcome of `V11Database::ingest_file_to_storage`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IngestFileOutcome {
    pub dry_run: bool,
    pub skipped_duplicate: bool,
    pub journal_id: Option<i64>,
    pub hash_hex: String,
    pub byte_size: u64,
}

fn resolve_storage_key(conn: &rusqlite::Connection, storage_id: &str) -> DbResult<i64> {
    conn.query_row(
        "SELECT storage_key FROM storage_config WHERE id = ?1",
        params![storage_id],
        |r| r.get(0),
    )
    .optional()?
    .ok_or_else(|| DbError::InvalidInput(format!("unknown storage '{storage_id}'")))
}

fn is_sidecar_input(item: &UpsertFileInput) -> bool {
    item.media_kind == MediaKind::Other
        && matches!(item.format.to_ascii_lowercase().as_str(), "xmp" | "thm")
}

fn parent_dir_of(rel_path: &str) -> &str {
    match rel_path.rfind('/') {
        Some(idx) => &rel_path[..idx],
        None => "",
    }
}

fn upsert_content_metadata_in_tx(
    tx: &Transaction<'_>,
    content_id: i64,
    meta: &wing_photovault_core::model::ExtractedMetadata,
    now_ns: i64,
) -> DbResult<()> {
    validate_extracted_metadata(content_id, meta)?;
    tx.execute(
        "INSERT INTO content_metadata (
            content_id, extractor, captured_at, captured_subsec, captured_offset_minutes,
            camera_make, camera_model, camera_serial, lens_model_raw, lens_model,
            focal_length_mm, focal_length_35mm, f_number, shutter_speed_s, shutter_speed_str,
            iso, exposure_bias, width, height, orientation, gps_lat, gps_lon,
            duration_ms, fps, raw_json, extracted_at
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5,
            ?6, ?7, ?8, ?9, ?10,
            ?11, ?12, ?13, ?14, ?15,
            ?16, ?17, ?18, ?19, ?20, ?21, ?22,
            ?23, ?24, ?25, ?26
         )
         ON CONFLICT(content_id) DO UPDATE SET
            extractor = excluded.extractor,
            captured_at = excluded.captured_at,
            captured_subsec = excluded.captured_subsec,
            captured_offset_minutes = excluded.captured_offset_minutes,
            camera_make = excluded.camera_make,
            camera_model = excluded.camera_model,
            camera_serial = excluded.camera_serial,
            lens_model_raw = excluded.lens_model_raw,
            lens_model = excluded.lens_model,
            focal_length_mm = excluded.focal_length_mm,
            focal_length_35mm = excluded.focal_length_35mm,
            f_number = excluded.f_number,
            shutter_speed_s = excluded.shutter_speed_s,
            shutter_speed_str = excluded.shutter_speed_str,
            iso = excluded.iso,
            exposure_bias = excluded.exposure_bias,
            width = excluded.width,
            height = excluded.height,
            orientation = excluded.orientation,
            gps_lat = excluded.gps_lat,
            gps_lon = excluded.gps_lon,
            duration_ms = excluded.duration_ms,
            fps = excluded.fps,
            raw_json = COALESCE(excluded.raw_json, content_metadata.raw_json),
            extracted_at = excluded.extracted_at",
        params![
            content_id,
            meta.extractor,
            meta.captured_at,
            meta.captured_subsec,
            meta.captured_offset_minutes,
            meta.camera_make,
            meta.camera_model,
            meta.camera_serial,
            meta.lens_model_raw,
            meta.lens_model,
            meta.focal_length_mm,
            meta.focal_length_35mm,
            meta.f_number,
            meta.shutter_speed_s,
            meta.shutter_speed_str,
            meta.iso,
            meta.exposure_bias,
            meta.width,
            meta.height,
            meta.orientation,
            meta.gps_lat,
            meta.gps_lon,
            meta.duration_ms,
            meta.fps,
            meta.raw_json,
            now_ns,
        ],
    )?;
    Ok(())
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

fn hash_file_blake3(path: &Path) -> DbResult<(u64, String)> {
    let out = hash_file(path, HashAlgorithm::Blake3, false)
        .map_err(|e| DbError::InvalidInput(format!("failed to hash '{}': {e}", path.display())))?;
    Ok((out.bytes_read, out.hash_hex))
}

/// Validates inside the caller's write transaction that `scan_run_id` exists, targets a concrete
/// `storage_key`, is currently `'running'`, and has NOT been superseded by a newer scan on the
/// same storage. Returns `(storage_key, started_at)`.
fn validate_scan_run_for_write_in_tx(
    tx: &rusqlite::Connection,
    scan_run_id: i64,
) -> DbResult<(i64, i64)> {
    let run_row: Option<(Option<i64>, String, i64)> = tx
        .query_row(
            "SELECT storage_key, status, started_at FROM scan_runs WHERE id = ?1",
            params![scan_run_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((run_sk, run_status, run_started_at)) = run_row else {
        return Err(DbError::InvalidInput(format!(
            "refusing scan write: unknown scan_run_id #{scan_run_id}"
        )));
    };
    let Some(sk) = run_sk else {
        return Err(DbError::InvalidInput(format!(
            "refusing scan write: scan_run_id #{scan_run_id} has no target storage_key"
        )));
    };
    if run_status != "running" {
        return Err(DbError::InvalidInput(format!(
            "refusing scan write: scan_run_id #{scan_run_id} has non-active status '{run_status}' (expected 'running')"
        )));
    }
    let newer_run: Option<i64> = tx
        .query_row(
            "SELECT id FROM scan_runs
             WHERE storage_key = ?1
               AND (started_at > ?2 OR (started_at = ?2 AND id > ?3))
             LIMIT 1",
            params![sk, run_started_at, scan_run_id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(newer_id) = newer_run {
        return Err(DbError::InvalidInput(format!(
            "refusing scan write: scan_run_id #{scan_run_id} is superseded by newer scan_run_id #{newer_id} on storage_key {sk}"
        )));
    }
    Ok((sk, run_started_at))
}

impl V11Database {
    // -----------------------------------------------------------------------
    // Duplicate / Content Pre-filtering (for parallel ingest & scan)
    // -----------------------------------------------------------------------

    pub fn load_present_content_sizes(&self) -> DbResult<HashSet<u64>> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT c.byte_size
             FROM contents c
             JOIN files f ON f.content_id = c.id
             WHERE f.presence = 'present'",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
        let mut set = HashSet::new();
        for r in rows {
            let sz = r?;
            if sz >= 0 {
                set.insert(sz as u64);
            }
        }
        Ok(set)
    }

    pub fn has_present_content_size(&self, byte_size: u64) -> DbResult<bool> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT EXISTS(
                SELECT 1
                FROM contents c
                CROSS JOIN files f ON f.content_id = c.id
                WHERE c.byte_size = ?1
                  AND f.presence = 'present'
            )",
        )?;
        Ok(stmt.query_row([byte_size as i64], |r| r.get(0))?)
    }

    pub fn has_present_content_size_and_partial(
        &self,
        byte_size: u64,
        partial_hash: &str,
    ) -> DbResult<bool> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT EXISTS(
                SELECT 1
                FROM contents c
                CROSS JOIN files f ON f.content_id = c.id
                WHERE c.byte_size = ?1
                  AND (c.partial_hash = ?2 OR c.partial_hash IS NULL)
                  AND f.presence = 'present'
            )",
        )?;
        Ok(stmt.query_row(params![byte_size as i64, partial_hash], |r| r.get(0))?)
    }

    pub fn has_present_content_hash(
        &self,
        algo: HashAlgorithm,
        hash_hex: &str,
    ) -> DbResult<bool> {
        let exists: i64 = self.conn.query_row(
            "SELECT EXISTS(
                SELECT 1
                FROM contents c
                JOIN files f ON f.content_id = c.id
                WHERE c.hash_algo = ?1
                  AND c.hash_hex = ?2
                  AND f.presence = 'present'
            )",
            params![algo.as_str(), hash_hex],
            |r| r.get(0),
        )?;
        Ok(exists != 0)
    }

    // -----------------------------------------------------------------------
    // Scan Runs & Incremental File Index
    // -----------------------------------------------------------------------

    pub fn start_scan_run(&self, storage_id: &str, mode: &str) -> DbResult<i64> {
        let sk = resolve_storage_key(&self.conn, storage_id)?;
        let now = now_utc_ns()?;
        self.conn.execute(
            "INSERT INTO scan_runs (storage_key, started_at, mode, status)
             VALUES (?1, ?2, ?3, 'running')",
            params![sk, now, mode],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn finish_scan_run(&self, summary: &ScanRunSummary, message: Option<&str>) -> DbResult<()> {
        let now = now_utc_ns()?;
        self.conn.execute(
            "UPDATE scan_runs
             SET finished_at = ?1,
                 status = ?2,
                 files_scanned = ?3,
                 files_added = ?4,
                 files_updated = ?5,
                 files_skipped = ?6,
                 files_missing = ?7,
                 bytes_hashed = ?8,
                 error_count = ?9,
                 message = ?10
             WHERE id = ?11",
            params![
                now,
                summary.status,
                summary.files_scanned as i64,
                summary.files_added as i64,
                summary.files_updated as i64,
                summary.files_skipped as i64,
                summary.files_missing as i64,
                summary.bytes_hashed as i64,
                summary.error_count as i64,
                message,
                summary.scan_run_id,
            ],
        )?;
        Ok(())
    }

    pub fn scan_file_count(&self, storage_id: &str) -> DbResult<usize> {
        let sk = resolve_storage_key(&self.conn, storage_id)?;
        Ok(self.conn.query_row(
            "SELECT count(*) FROM files INDEXED BY idx_files_storage_presence
             WHERE storage_key = ?1 AND presence = 'present'
               AND role NOT IN ('deleted', 'trashed', 'quarantined')",
            params![sk],
            |row| row.get(0),
        )?)
    }

    pub fn load_storage_file_index(
        &self,
        storage_id: &str,
    ) -> DbResult<HashMap<String, ExistingFileSig>> {
        let sk = resolve_storage_key(&self.conn, storage_id)?;
        let mut stmt = self.conn.prepare(
            "SELECT id, rel_path, byte_size, mtime_ns, content_id, asset_id
             FROM files
             WHERE storage_key = ?1
               AND presence = 'present'
               AND role NOT IN ('deleted', 'trashed', 'quarantined')",
        )?;
        let rows = stmt.query_map(params![sk], |r| {
            let rel_path: String = r.get(1)?;
            let sig = ExistingFileSig {
                file_id: r.get(0)?,
                byte_size: r.get::<_, i64>(2)? as u64,
                mtime_ns: r.get(3)?,
                content_id: r.get(4)?,
                asset_id: r.get(5)?,
            };
            Ok((rel_path, sig))
        })?;
        let mut map = HashMap::new();
        for row in rows {
            let (k, v) = row?;
            map.insert(k, v);
        }
        Ok(map)
    }

    /// Updates existence check timestamp (`last_seen_at`) WITHOUT overwriting `last_verified_at`.
    pub fn touch_unchanged_files(&self, file_ids: &[i64], scan_run_id: i64) -> DbResult<()> {
        if file_ids.is_empty() {
            return Ok(());
        }
        let now = now_utc_ns()?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let (run_sk, _) = validate_scan_run_for_write_in_tx(&tx, scan_run_id)?;
        let mut restored = false;
        {
            let mut check = tx.prepare_cached(
                "SELECT storage_key, last_seen_scan_id FROM files WHERE id = ?1",
            )?;
            let mut stmt = tx.prepare_cached(
                "UPDATE files SET last_seen_scan_id = ?1, last_seen_at = ?2, updated_at = ?2
                 WHERE id = ?3 AND presence = 'present'",
            )?;
            let mut restore = tx.prepare_cached(
                "UPDATE files SET presence = 'present', last_seen_scan_id = ?1,
                    last_seen_at = ?2, updated_at = ?2 WHERE id = ?3",
            )?;
            for &fid in file_ids {
                if let Some((file_sk, prev_scan_id)) = check
                    .query_row(params![fid], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?)))
                    .optional()?
                {
                    if file_sk != run_sk {
                        return Err(DbError::InvalidInput(format!(
                            "refusing touch_unchanged_files: file #{fid} belongs to storage_key {file_sk}, not scan_run #{scan_run_id} (storage_key {run_sk})"
                        )));
                    }
                    if let Some(prev) = prev_scan_id {
                        if prev > scan_run_id {
                            return Err(DbError::InvalidInput(format!(
                                "refusing touch_unchanged_files: file #{fid} was already observed by newer scan_run #{prev} (> #{scan_run_id})"
                            )));
                        }
                    }
                }
                if stmt.execute(params![scan_run_id, now, fid])? == 0 {
                    restored |= restore.execute(params![scan_run_id, now, fid])? > 0;
                }
            }
        }
        if restored {
            bump_v11_catalog_generation(&tx)?;
        }
        tx.commit()?;
        Ok(())
    }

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
                let k = resolve_storage_key(&tx, &item.storage_id)?;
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
            super::journal::insert_entry_in_tx(&tx, entry, now)?;
        }
        let new_gen = bump_v11_catalog_generation(&tx)?;
        tx.commit()?;
        Ok(UpsertBatchReport {
            added,
            updated,
            replaced,
            offset_conflicts,
            new_catalog_generation: new_gen,
        })
    }

    // -----------------------------------------------------------------------
    // Mark Unseen as Missing (Fail Closed: offline/unobserved != missing)
    // -----------------------------------------------------------------------

    /// Mark present files on `storage_id` not seen in `scan_run_id` as `'missing'`.
    ///
    /// **Fail Closed (Safety Invariant #5)**: refuses if `storage_id` is retired, unobserved,
    /// offline, or failed on `host_id` (`mount_probe.state != 'online'`). Offline is NEVER missing.
    pub fn mark_unseen_as_missing(
        &self,
        storage_id: &str,
        host_id: &str,
        scan_run_id: i64,
    ) -> DbResult<u64> {
        let now = now_utc_ns()?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let row: Option<(i64, i64)> = tx
            .query_row(
                "SELECT storage_key, retired FROM storage_config WHERE id = ?1",
                params![storage_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((sk, retired)) = row else {
            return Err(DbError::InvalidInput(format!(
                "unknown storage '{storage_id}'"
            )));
        };
        if retired != 0 {
            return Err(DbError::InvalidInput(format!(
                "refusing mark_unseen_as_missing on retired storage '{storage_id}'"
            )));
        }
        let probe_state: Option<String> = tx
            .query_row(
                "SELECT state FROM mount_probe WHERE storage_key = ?1 AND host_id = ?2",
                params![sk, host_id],
                |r| r.get(0),
            )
            .optional()?;
        if probe_state.as_deref() != Some("online") {
            return Err(DbError::InvalidInput(format!(
                "refusing mark_unseen_as_missing on storage '{storage_id}' (host '{host_id}'): observed state is '{}' (offline/unobserved is NOT missing)",
                probe_state.as_deref().unwrap_or("unobserved")
            )));
        }

        // Verify scan_run_id exists, belongs to this exact storage_key, is a full/incremental scan,
        // and has not been superseded by a newer scan on the same storage.
        let run_row: Option<(Option<i64>, String, String, i64)> = tx
            .query_row(
                "SELECT storage_key, mode, status, started_at FROM scan_runs WHERE id = ?1",
                params![scan_run_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((run_sk, run_mode, run_status, run_started_at)) = run_row else {
            return Err(DbError::InvalidInput(format!(
                "refusing mark_unseen_as_missing: unknown scan_run_id #{scan_run_id}"
            )));
        };
        if run_sk != Some(sk) {
            return Err(DbError::InvalidInput(format!(
                "refusing mark_unseen_as_missing: scan_run_id #{scan_run_id} belongs to storage_key {:?}, not '{}' (storage_key {sk})",
                run_sk, storage_id
            )));
        }
        if !matches!(run_mode.as_str(), "full" | "incremental") {
            return Err(DbError::InvalidInput(format!(
                "refusing mark_unseen_as_missing: scan_run_id #{scan_run_id} mode '{run_mode}' is not eligible for missing detection (expected 'full' or 'incremental')"
            )));
        }
        if !matches!(run_status.as_str(), "running" | "completed") {
            return Err(DbError::InvalidInput(format!(
                "refusing mark_unseen_as_missing: scan_run_id #{scan_run_id} has non-eligible status '{run_status}'"
            )));
        }
        let newer_run: Option<i64> = tx
            .query_row(
                "SELECT id FROM scan_runs
                 WHERE storage_key = ?1
                   AND (started_at > ?2 OR (started_at = ?2 AND id > ?3))
                 LIMIT 1",
                params![sk, run_started_at, scan_run_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(newer_id) = newer_run {
            return Err(DbError::InvalidInput(format!(
                "refusing mark_unseen_as_missing: scan_run_id #{scan_run_id} is superseded by newer scan_run_id #{newer_id} on storage '{storage_id}'"
            )));
        }

        let marked = tx.execute(
            "UPDATE files
             SET presence = 'missing', updated_at = ?1
             WHERE storage_key = ?2
               AND presence = 'present'
               AND role NOT IN ('deleted', 'trashed', 'quarantined')
               AND (last_seen_scan_id IS NULL OR last_seen_scan_id < ?3)",
            params![now, sk, scan_run_id],
        )? as u64;
        if marked > 0 {
            bump_v11_catalog_generation(&tx)?;
        }
        tx.commit()?;
        Ok(marked)
    }

    // -----------------------------------------------------------------------
    // RAW + JPEG Pairing (merges via D4 `merge_assets` with permanent redirects)
    // -----------------------------------------------------------------------

    /// Pair unambiguous same-directory, same-stem RAW + JPEG files on `storage_id` into a single
    /// Asset, merging the JPEG's Asset into the RAW's Asset via `merge_assets` (preserving
    /// permanent `asset_redirects` and recomputing B2 `chosen` representative).
    ///
    /// Ambiguous groups (multiple distinct RAW or JPEG assets for the same `(dir, stem)`) or
    /// curation/override/pending-journal conflicts are skipped safely rather than force-merged.
    pub fn pair_raw_jpeg_assets(&self, storage_id: &str) -> DbResult<PairReport> {
        let sk = resolve_storage_key(&self.conn, storage_id)?;
        let mut stmt = self.conn.prepare(
            "SELECT f.rel_path, f.file_stem, f.asset_id, c.media_kind, lower(c.format)
             FROM files f
             JOIN contents c ON c.id = f.content_id
             WHERE f.storage_key = ?1
               AND f.presence = 'present'
               AND f.asset_id IS NOT NULL
               AND f.role NOT IN ('deleted', 'trashed', 'quarantined')
               AND (c.media_kind = 'raw' OR lower(c.format) IN ('jpg', 'jpeg'))",
        )?;

        // Group by (parent_dir_lower, file_stem_lower) -> (raw_asset_ids, jpeg_asset_ids)
        let mut groups: BTreeMap<(String, String), (BTreeSet<i64>, BTreeSet<i64>)> = BTreeMap::new();
        let mut rows = stmt.query(params![sk])?;
        while let Some(r) = rows.next()? {
            let rel_path: String = r.get(0)?;
            let stem: String = r.get(1)?;
            let aid: i64 = r.get(2)?;
            let kind: String = r.get(3)?;
            let dir = parent_dir_of(&rel_path).to_ascii_lowercase();
            let key = (dir, stem.to_ascii_lowercase());
            let entry = groups.entry(key).or_default();
            if kind == "raw" {
                entry.0.insert(aid);
            } else {
                entry.1.insert(aid);
            }
        }
        drop(rows);
        drop(stmt);

        // Aggregate all per-directory 1:1 candidate edges globally by Asset ID before merging so a
        // shared JPEG Asset copied across multiple directories never transitively merges distinct RAWs.
        let mut report = PairReport::default();
        let mut candidate_edges: BTreeSet<(i64, i64)> = BTreeSet::new();
        for (_key, (raw_ids, jpg_ids)) in groups {
            if raw_ids.is_empty() || jpg_ids.is_empty() {
                continue;
            }
            if raw_ids.len() > 1 || jpg_ids.len() > 1 {
                report.ambiguous_skipped += 1;
                continue;
            }
            let raw_aid = *raw_ids.iter().next().unwrap();
            let jpg_aid = *jpg_ids.iter().next().unwrap();
            if raw_aid == jpg_aid {
                continue;
            }
            candidate_edges.insert((raw_aid, jpg_aid));
        }

        let mut raw_to_jpgs: BTreeMap<i64, BTreeSet<i64>> = BTreeMap::new();
        let mut jpg_to_raws: BTreeMap<i64, BTreeSet<i64>> = BTreeMap::new();
        for &(raw_aid, jpg_aid) in &candidate_edges {
            raw_to_jpgs.entry(raw_aid).or_default().insert(jpg_aid);
            jpg_to_raws.entry(jpg_aid).or_default().insert(raw_aid);
        }

        for (raw_aid, jpg_aid) in candidate_edges {
            // Skip any Asset participating in >1 candidate pairing across directories.
            if raw_to_jpgs.get(&raw_aid).is_none_or(|s| s.len() != 1)
                || jpg_to_raws.get(&jpg_aid).is_none_or(|s| s.len() != 1)
            {
                report.ambiguous_skipped += 1;
                continue;
            }
            // Never merge a JPEG-side Asset that already owns a RAW content into another RAW Asset.
            let jpg_already_has_raw: bool = self.conn.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM asset_contents ac
                    JOIN contents c ON c.id = ac.content_id
                    WHERE ac.asset_id = ?1 AND c.media_kind = 'raw'
                 )",
                params![jpg_aid],
                |r| r.get(0),
            )?;
            if jpg_already_has_raw {
                report.ambiguous_skipped += 1;
                continue;
            }
            // Never merge a new JPEG Asset into a RAW-side Asset that already owns a different JPEG content.
            let raw_already_has_jpeg: bool = self.conn.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM asset_contents ac
                    JOIN contents c ON c.id = ac.content_id
                    WHERE ac.asset_id = ?1 AND lower(c.format) IN ('jpg', 'jpeg')
                 )",
                params![raw_aid],
                |r| r.get(0),
            )?;
            if raw_already_has_jpeg {
                report.ambiguous_skipped += 1;
                continue;
            }
            match self.merge_assets(jpg_aid, raw_aid) {
                Ok(_) => report.pairs_merged += 1,
                Err(_) => report.ambiguous_skipped += 1,
            }
        }
        Ok(report)
    }

    // -----------------------------------------------------------------------
    // Sidecar (.xmp/.thm) & Companion Video Linking
    // -----------------------------------------------------------------------

    /// Link unlinked sidecars (`.xmp`, `.thm`) on `storage_id` to their unambiguous parent media
    /// Asset in the same directory, respecting the B1 0/1-parent invariant (reports `SidecarConflict`
    /// if a sidecar's `content_id` already belongs to a different Asset).
    pub fn link_sidecar_files(&self, storage_id: &str) -> DbResult<SidecarLinkReport> {
        let sk = resolve_storage_key(&self.conn, storage_id)?;

        // 1. Build (dir_lower, stem_lower) -> Set<asset_id> of present primary media files on `sk`.
        let mut parent_map: HashMap<(String, String), BTreeSet<i64>> = HashMap::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT f.rel_path, f.file_stem, f.asset_id
                 FROM files f
                 JOIN contents c ON c.id = f.content_id
                 WHERE f.storage_key = ?1
                   AND f.presence = 'present'
                   AND f.asset_id IS NOT NULL
                   AND f.role NOT IN ('deleted', 'trashed', 'quarantined')
                   AND c.media_kind IN ('raw', 'image', 'video')",
            )?;
            let mut rows = stmt.query(params![sk])?;
            while let Some(r) = rows.next()? {
                let rel_path: String = r.get(0)?;
                let stem: String = r.get(1)?;
                let aid: i64 = r.get(2)?;
                let key = (
                    parent_dir_of(&rel_path).to_ascii_lowercase(),
                    stem.to_ascii_lowercase(),
                );
                parent_map.entry(key).or_default().insert(aid);
            }
        }

        // 2. Scan unlinked sidecar files on `sk`.
        let mut sidecars: Vec<(i64, String, String, i64)> = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT f.id, f.rel_path, f.file_name, f.content_id
                 FROM files f
                 JOIN contents c ON c.id = f.content_id
                 WHERE f.storage_key = ?1
                   AND f.presence = 'present'
                   AND f.asset_id IS NULL
                   AND f.content_id IS NOT NULL
                   AND f.role NOT IN ('deleted', 'trashed', 'quarantined')
                   AND lower(c.format) IN ('xmp', 'thm')
                 ORDER BY f.id ASC",
            )?;
            let mut rows = stmt.query(params![sk])?;
            while let Some(r) = rows.next()? {
                sidecars.push((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?));
            }
        }

        let mut report = SidecarLinkReport::default();
        for (file_id, rel_path, file_name, content_id) in sidecars {
            let Some(stem) = sidecar_parent_stem(&file_name) else {
                report.unmatched_or_ambiguous += 1;
                continue;
            };
            let key = (
                parent_dir_of(&rel_path).to_ascii_lowercase(),
                stem.to_ascii_lowercase(),
            );
            let Some(candidates) = parent_map.get(&key) else {
                report.unmatched_or_ambiguous += 1;
                continue;
            };
            if candidates.len() != 1 {
                report.unmatched_or_ambiguous += 1;
                continue;
            }
            let target_aid = *candidates.iter().next().unwrap();

            if let Some(existing_owner) = self.get_content_asset(content_id)? {
                if existing_owner != target_aid {
                    report.conflicts.push(SidecarConflict {
                        file_id,
                        storage_id: storage_id.to_string(),
                        rel_path,
                        candidate_asset_id: target_aid,
                        existing_asset_ids: vec![existing_owner],
                    });
                    continue;
                }
            }

            self.bind_file_to_asset(file_id, target_aid)?;
            report.linked += 1;
        }

        Ok(report)
    }

    // -----------------------------------------------------------------------
    // Safe Ingest Copy with Journal + Flush + Hash Verification
    // -----------------------------------------------------------------------

    /// Safely copy `req.src_path` into the live-verified mount root of `req.dst_storage_id`
    /// on `req.host_id` at `req.dst_rel_path` and register it in v11.
    ///
    /// Safety invariants enforced:
    /// - Uses D3a `verify_live_for_operation` (`V11StoragePolicy::ManagedWrite`) BEFORE creating
    ///   any directory or touching disk — in BOTH real and `dry_run` modes.
    /// - Resolves the destination root strictly from the verified host mount; rejects any
    ///   mismatched `expected_dst_root`, offline/unmounted/misconnected storage, or `read_only` /
    ///   `external` / `backup` / `retired` target.
    /// - `dry_run = true`: performs ZERO filesystem or DB writes while running the exact same
    ///   authorization and conflict checks.
    /// - Skips already-present duplicate content hash without creating duplicate copies/Assets.
    /// - Refuses to overwrite an existing destination file with DIFFERENT content (including when
    ///   a file appears concurrently after the pre-check: re-hashes the destination and fails
    ///   closed with `JournalState::Failed` if it does not match).
    /// - Records `journal_history` + `journal_pending` (`planned` -> `copied` -> `verified` -> `committed`).
    /// - Writes to a temporary sibling file, flushes (`sync_all`), verifies byte size + BLAKE3 hash,
    ///   publishes via non-overwriting `hard_link`, registers in DB, and commits journal.
    ///   Never deletes `src_path`.
    pub fn ingest_file_to_storage(&self, req: &IngestFileRequest<'_>) -> DbResult<IngestFileOutcome> {
        self.ingest_file_to_storage_inner(req, None::<fn(&Path)>)
    }

    fn ingest_file_to_storage_inner<F>(
        &self,
        req: &IngestFileRequest<'_>,
        after_planned_hook: Option<F>,
    ) -> DbResult<IngestFileOutcome>
    where
        F: FnOnce(&Path),
    {
        validate_safe_rel_path(req.dst_rel_path)?;

        // 1. Live-probe and authorize destination storage on `req.host_id` FIRST (also in dry-run,
        //    with zero DB/FS writes) before creating any directory or touching disk.
        let assessment = self.verify_live_for_operation(
            req.dst_storage_id,
            req.host_id,
            V11StoragePolicy::ManagedWrite,
            req.identity_req,
            false,
            req.dry_run,
        )?;
        let verified_root = assessment.root_path.ok_or_else(|| {
            DbError::InvalidInput(format!(
                "storage '{}' has no verified mount root on host '{}'",
                req.dst_storage_id, req.host_id
            ))
        })?;
        if let Some(expected) = req.expected_dst_root {
            let canon_expected = fs::canonicalize(expected).map_err(|e| {
                DbError::InvalidInput(format!(
                    "expected destination root '{}' is not accessible: {e}",
                    expected.display()
                ))
            })?;
            let canon_verified = fs::canonicalize(&verified_root).map_err(|e| {
                DbError::InvalidInput(format!(
                    "verified mount root '{}' is not accessible: {e}",
                    verified_root.display()
                ))
            })?;
            if canon_expected != canon_verified {
                return Err(DbError::InvalidInput(format!(
                    "refusing ingest: expected_dst_root '{}' does not match verified mount root '{}' for storage '{}' on host '{}'",
                    expected.display(),
                    verified_root.display(),
                    req.dst_storage_id,
                    req.host_id
                )));
            }
        }

        let (src_size, src_hash) = hash_file_blake3(req.src_path)?;

        // Check duplicate content already present in catalog.
        if self.has_present_content_hash(HashAlgorithm::Blake3, &src_hash)? {
            return Ok(IngestFileOutcome {
                dry_run: req.dry_run,
                skipped_duplicate: true,
                journal_id: None,
                hash_hex: src_hash,
                byte_size: src_size,
            });
        }

        let dst_sk = resolve_storage_key(&self.conn, req.dst_storage_id)?;
        ensure_path_not_reserved_by_retained(
            &self.conn,
            dst_sk,
            req.dst_storage_id,
            req.dst_rel_path,
        )?;
        let dst_path = verified_root.join(req.dst_rel_path);
        ensure_physical_path_not_aliased_to_retained(
            &self.conn,
            dst_sk,
            req.dst_storage_id,
            &verified_root,
            &dst_path,
        )?;
        if dst_path.try_exists()? {
            let (dst_size, dst_hash) = hash_file_blake3(&dst_path)?;
            if dst_size != src_size || dst_hash != src_hash {
                return Err(DbError::InvalidInput(format!(
                    "refusing to overwrite differing content at '{}' (src {}:{}, dst {}:{})",
                    dst_path.display(),
                    src_size,
                    src_hash,
                    dst_size,
                    dst_hash
                )));
            }
        }

        if req.dry_run {
            return Ok(IngestFileOutcome {
                dry_run: true,
                skipped_duplicate: false,
                journal_id: None,
                hash_hex: src_hash,
                byte_size: src_size,
            });
        }

        // 2. Journal Planned (creates journal_history + journal_pending).
        // Persist an absolute source path (without following symlinks) so crash recovery
        // from a different working directory can never resolve a relative path ambiguously.
        let abs_src_path = std::path::absolute(req.src_path)?;
        let journal_id = self.insert_journal_entry(&JournalEntryInput {
            op_group_id: req.op_group_id.to_string(),
            op_type: JournalOpType::Ingest,
            state: JournalState::Planned,
            host_id: Some(req.host_id.to_string()),
            asset_id: None,
            file_id: None,
            src_storage_id: None,
            src_rel_path: Some(abs_src_path.to_string_lossy().to_string()),
            dst_storage_id: Some(req.dst_storage_id.to_string()),
            dst_rel_path: Some(req.dst_rel_path.to_string()),
            expected_algo: Some("blake3".to_string()),
            expected_hash: Some(src_hash.clone()),
            actual_hash: None,
            byte_size: Some(src_size as i64),
            error_message: None,
        })?;

        if let Some(hook) = after_planned_hook {
            hook(&dst_path);
        }

        // 3. Copy to temp file, flush, verify size + hash, publish to dst_path.
        let mut observed_actual_hash: Option<String> = None;
        let copy_res = (|| -> DbResult<()> {
            if let Some(parent) = dst_path.parent() {
                fs::create_dir_all(parent)?;
            }
            if !dst_path.try_exists()? {
                let tmp_name = format!(
                    ".wingpv-tmp-{}-{}",
                    journal_id,
                    Uuid::now_v7()
                );
                let tmp_path = dst_path
                    .parent()
                    .unwrap_or(&verified_root)
                    .join(tmp_name);

                let mut src_f = File::open(req.src_path)?;
                let mut tmp_f = File::create(&tmp_path)?;
                let mut buf = [0u8; 64 * 1024];
                loop {
                    let n = src_f.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    tmp_f.write_all(&buf[..n])?;
                }
                tmp_f.sync_all()?;
                drop(tmp_f);

                self.update_journal_state(journal_id, JournalState::Copied, None, None)?;

                let (ver_size, ver_hash) = hash_file_blake3(&tmp_path)?;
                observed_actual_hash = Some(ver_hash.clone());
                if ver_size != src_size || ver_hash != src_hash {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(DbError::InvalidInput(format!(
                        "post-copy verification mismatch for '{}' (expected {}:{}, got {}:{})",
                        dst_path.display(),
                        src_size,
                        src_hash,
                        ver_size,
                        ver_hash
                    )));
                }
                self.update_journal_state(
                    journal_id,
                    JournalState::Verified,
                    Some(&ver_hash),
                    None,
                )?;
                // Publish atomically without overwriting any file that appeared concurrently.
                if let Err(link_err) = fs::hard_link(&tmp_path, &dst_path) {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(DbError::Io(link_err));
                }
                let _ = fs::remove_file(&tmp_path);
            } else {
                // Destination appeared concurrently or already existed: MUST re-measure actual size
                // and BLAKE3 hash on disk and fail closed if it differs from src!
                let (dst_size, dst_hash) = hash_file_blake3(&dst_path)?;
                observed_actual_hash = Some(dst_hash.clone());
                if dst_size != src_size || dst_hash != src_hash {
                    return Err(DbError::InvalidInput(format!(
                        "destination '{}' appeared with differing content (expected {}:{}, actual {}:{})",
                        dst_path.display(),
                        src_size,
                        src_hash,
                        dst_size,
                        dst_hash
                    )));
                }
                self.update_journal_state(
                    journal_id,
                    JournalState::Verified,
                    Some(&dst_hash),
                    None,
                )?;
            }

            // 4. Register in v11 catalog.
            let file_name = Path::new(req.dst_rel_path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(req.dst_rel_path)
                .to_string();
            let file_stem = Path::new(&file_name)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(&file_name)
                .to_string();
            let ext = Path::new(&file_name)
                .extension()
                .and_then(|s| s.to_str())
                .map(|e| format!(".{}", e.to_ascii_lowercase()))
                .unwrap_or_default();

            let input = UpsertFileInput {
                storage_id: req.dst_storage_id.to_string(),
                rel_path: req.dst_rel_path.to_string(),
                file_name,
                file_stem,
                ext,
                byte_size: src_size,
                mtime_ns: now_utc_ns()?,
                ctime_ns: None,
                media_kind: req.media_kind,
                format: req.format.to_string(),
                role: FileRole::Original,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: src_hash.clone(),
                partial_hash: None,
                metadata: req.metadata.clone(),
            };
            self.upsert_scanned_batch(&[input], req.scan_run_id)?;
            self.update_journal_state(
                journal_id,
                JournalState::Committed,
                observed_actual_hash.as_deref(),
                None,
            )?;
            Ok(())
        })();

        if let Err(err) = copy_res {
            let _ = self.update_journal_state(
                journal_id,
                JournalState::Failed,
                observed_actual_hash.as_deref(),
                Some(&err.to_string()),
            );
            return Err(err);
        }

        Ok(IngestFileOutcome {
            dry_run: false,
            skipped_duplicate: false,
            journal_id: Some(journal_id),
            hash_hex: src_hash,
            byte_size: src_size,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wing_photovault_core::model::ExtractedMetadata;

    fn seed_host(db: &V11Database, id: &str) {
        db.conn()
            .execute(
                "INSERT INTO hosts (id, name, os, created_at, updated_at)
                 VALUES (?1, 'Workstation', 'windows', 1000, 1000)",
                params![id],
            )
            .unwrap();
    }

    fn seed_storage(db: &V11Database, id: &str, tier: &str, access_mode: &str) -> i64 {
        db.conn()
            .execute(
                "INSERT INTO storage_config (
                    id, media_type, tier, created_at, updated_at, access_mode, retired
                 ) VALUES (?1, 'ssd', ?2, 1000, 1000, ?3, 0)",
                params![id, tier, access_mode],
            )
            .unwrap();
        db.conn().last_insert_rowid()
    }

    fn seed_online_probe(db: &V11Database, sk: i64, host_id: &str, root: &str) {
        db.conn()
            .execute(
                "INSERT INTO storage_mounts (storage_key, host_id, root_path, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 1000, 1000)",
                params![sk, host_id, root],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO mount_probe (storage_key, host_id, probe_id, checked_at, state)
                 VALUES (?1, ?2, 'p1', 1000, 'online')",
                params![sk, host_id],
            )
            .unwrap();
    }

    #[allow(clippy::too_many_arguments)]
    fn file_input(
        storage_id: &str,
        rel_path: &str,
        file_name: &str,
        file_stem: &str,
        ext: &str,
        media_kind: MediaKind,
        format: &str,
        role: FileRole,
        hash_hex: &str,
        byte_size: u64,
        meta: Option<ExtractedMetadata>,
    ) -> UpsertFileInput {
        UpsertFileInput {
            storage_id: storage_id.into(),
            rel_path: rel_path.into(),
            file_name: file_name.into(),
            file_stem: file_stem.into(),
            ext: ext.into(),
            byte_size,
            mtime_ns: 1000,
            ctime_ns: None,
            media_kind,
            format: format.into(),
            role,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash_hex.into(),
            partial_hash: None,
            metadata: meta,
        }
    }

    #[test]
    fn scan_new_incremental_duplicates_raw_jpeg_sidecars_multi_copy_and_rerun_idempotency() {
        let db = V11Database::create_in_memory().unwrap();
        seed_host(&db, "pc-1");
        let sk_hot = seed_storage(&db, "hot_1", "hot", "managed");
        let _sk_bak = seed_storage(&db, "bak_1", "backup", "managed");
        seed_online_probe(&db, sk_hot, "pc-1", "D:/Hot");

        let run1 = db.start_scan_run("hot_1", "full").unwrap();

        // 1. New RAW + JPEG pair + XMP sidecar + companion video + duplicate copy on bak_1.
        let batch = vec![
            file_input(
                "hot_1",
                "2026/IMG_0001.CR3",
                "IMG_0001.CR3",
                "IMG_0001",
                ".cr3",
                MediaKind::Raw,
                "cr3",
                FileRole::Original,
                "raw1111111111111",
                5000,
                Some(ExtractedMetadata {
                    extractor: "native-cr3".into(),
                    captured_at: Some("2026-06-01T12:00:00".into()),
                    camera_model: Some("Canon EOS R5".into()),
                    ..Default::default()
                }),
            ),
            file_input(
                "hot_1",
                "2026/IMG_0001.JPG",
                "IMG_0001.JPG",
                "IMG_0001",
                ".jpg",
                MediaKind::Image,
                "jpg",
                FileRole::Original,
                "jpg1111111111111",
                2000,
                Some(ExtractedMetadata {
                    extractor: "native".into(),
                    captured_at: Some("2026-06-01T12:00:00".into()),
                    captured_subsec: Some("07".into()),
                    captured_offset_minutes: Some(540),
                    camera_model: Some("Canon EOS R5".into()),
                    ..Default::default()
                }),
            ),
            file_input(
                "hot_1",
                "2026/IMG_0001.xmp",
                "IMG_0001.xmp",
                "IMG_0001",
                ".xmp",
                MediaKind::Other,
                "xmp",
                FileRole::Original,
                "xmp1111111111111",
                300,
                None,
            ),
            file_input(
                "hot_1",
                "2026/MVI_0002.MP4",
                "MVI_0002.MP4",
                "MVI_0002",
                ".mp4",
                MediaKind::Video,
                "mp4",
                FileRole::Original,
                "vid2222222222222",
                9000,
                Some(ExtractedMetadata {
                    extractor: "exiftool".into(),
                    captured_at: Some("2026-06-01T12:05:00".into()),
                    duration_ms: Some(4500),
                    fps: Some(29.97),
                    ..Default::default()
                }),
            ),
        ];
        let bak_batch = vec![
            // Duplicate backup copy of the RAW on bak_1 (MUST reuse the same Asset, no duplicate Asset!)
            file_input(
                "bak_1",
                "2026/IMG_0001.CR3",
                "IMG_0001.CR3",
                "IMG_0001",
                ".cr3",
                MediaKind::Raw,
                "cr3",
                FileRole::Backup,
                "raw1111111111111",
                5000,
                None,
            ),
        ];

        let rep1 = db.upsert_scanned_batch(&batch, run1).unwrap();
        assert_eq!(rep1.added, 4);
        assert_eq!(rep1.updated, 0);
        assert_eq!(rep1.replaced, 0);
        let run_bak1 = db.start_scan_run("bak_1", "full").unwrap();
        let rep_bak1 = db.upsert_scanned_batch(&bak_batch, run_bak1).unwrap();
        assert_eq!(rep_bak1.added, 1);
        assert_eq!(db.count_live_assets().unwrap(), 3); // RAW, JPG, Video (XMP unlinked)

        // Pair RAW + JPEG -> merges JPG Asset into RAW Asset with permanent redirect,
        // and B2 Stage-2 refinement picks JPG (same second + subsec "07" + offset +540)!
        let pair = db.pair_raw_jpeg_assets("hot_1").unwrap();
        assert_eq!(pair.pairs_merged, 1);
        assert_eq!(db.count_live_assets().unwrap(), 2); // Paired photo + Video

        // Link XMP sidecar -> attaches cleanly to the paired photo Asset!
        let sc = db.link_sidecar_files("hot_1").unwrap();
        assert_eq!(sc.linked, 1);
        assert!(sc.conflicts.is_empty());

        let (st1, cov1, stats1) = db.refresh_standard_summaries(Some("pc-1")).unwrap();
        assert_eq!(st1.total_assets, 2);
        assert_eq!(st1.total_present_files, 5);
        assert_eq!(cov1.backed_up_contents, 1);

        // 2. Re-running the EXACT same batch + pair + sidecar link MUST be 100% idempotent!
        let run2 = db.start_scan_run("hot_1", "incremental").unwrap();
        let rep2 = db.upsert_scanned_batch(&batch, run2).unwrap();
        assert_eq!(rep2.added, 0);
        assert_eq!(rep2.updated, 4);
        assert_eq!(rep2.replaced, 0);
        let run_bak2 = db.start_scan_run("bak_1", "incremental").unwrap();
        let rep_bak2 = db.upsert_scanned_batch(&bak_batch, run_bak2).unwrap();
        assert_eq!(rep_bak2.added, 0);
        assert_eq!(rep_bak2.updated, 1);
        assert_eq!(db.pair_raw_jpeg_assets("hot_1").unwrap().pairs_merged, 0);
        assert_eq!(db.link_sidecar_files("hot_1").unwrap().linked, 0);

        let (st2, cov2, stats2) = db.refresh_standard_summaries(Some("pc-1")).unwrap();
        assert_eq!(serde_json::to_value(&st1).unwrap(), serde_json::to_value(&st2).unwrap());
        assert_eq!(serde_json::to_value(&cov1).unwrap(), serde_json::to_value(&cov2).unwrap());
        assert_eq!(serde_json::to_value(&stats1).unwrap(), serde_json::to_value(&stats2).unwrap());

        // 3. Same-path replacement (different hash at hot_1/2026/MVI_0002.MP4) creates a distinct
        //    Content & Asset instead of silently mutating the old Content!
        let replaced_item = file_input(
            "hot_1",
            "2026/MVI_0002.MP4",
            "MVI_0002.MP4",
            "MVI_0002",
            ".mp4",
            MediaKind::Video,
            "mp4",
            FileRole::Original,
            "vid2222222222999",
            9500,
            None,
        );
        let rep3 = db.upsert_scanned_batch(&[replaced_item], run2).unwrap();
        assert_eq!(rep3.updated, 1);
        assert_eq!(rep3.replaced, 1);
        assert_eq!(db.count_live_assets().unwrap(), 3);

        // 4. Offline/unobserved storage MUST refuse mark_unseen_as_missing (offline != missing)!
        assert!(db.mark_unseen_as_missing("bak_1", "pc-1", run2).is_err());
        // Online storage hot_1 marks unseen files cleanly (only the 1 replaced file was in run2? no, batch was also in run2).
        let run3 = db.start_scan_run("hot_1", "full").unwrap();
        let marked = db.mark_unseen_as_missing("hot_1", "pc-1", run3).unwrap();
        assert_eq!(marked, 4);
    }

    #[test]
    fn ingest_respects_dry_run_refuses_differing_overwrite_and_preserves_source_and_journal_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("sd_card");
        let dst_dir = dir.path().join("hot_vault");
        let ro_dir = dir.path().join("ro_vault");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();
        fs::create_dir_all(&ro_dir).unwrap();

        let src_file = src_dir.join("IMG_100.JPG");
        fs::write(&src_file, b"original-photo-bytes-100").unwrap();

        let db = V11Database::create_in_memory().unwrap();
        seed_host(&db, "pc-1");
        let sk_hot = seed_storage(&db, "hot_1", "hot", "managed");
        let sk_ro = seed_storage(&db, "ro_1", "backup", "read_only");
        seed_online_probe(&db, sk_hot, "pc-1", dst_dir.to_str().unwrap());
        seed_online_probe(&db, sk_ro, "pc-1", ro_dir.to_str().unwrap());
        let run_id = db.start_scan_run("hot_1", "ingest").unwrap();

        // 1. dry_run performs ZERO filesystem writes and ZERO DB writes!
        let gen_before = db.catalog_generation().unwrap();
        let dry = db
            .ingest_file_to_storage(&IngestFileRequest {
                op_group_id: "ing-dry",
                host_id: "pc-1",
                dst_storage_id: "hot_1",
                expected_dst_root: Some(&dst_dir),
                dst_rel_path: "2026/IMG_100.JPG",
                src_path: &src_file,
                scan_run_id: run_id,
                media_kind: MediaKind::Image,
                format: "jpg",
                metadata: None,
                identity_req: IdentityRequirement::AllowUnregistered,
                dry_run: true,
            })
            .unwrap();
        assert!(dry.dry_run);
        assert!(!dst_dir.join("2026/IMG_100.JPG").exists());
        assert_eq!(db.count_live_assets().unwrap(), 0);
        assert_eq!(db.catalog_generation().unwrap(), gen_before);
        assert_eq!(db.count_pending_journal().unwrap(), 0);

        // 2. Real ingest copies, verifies, registers in DB, commits journal, and preserves source!
        let real = db
            .ingest_file_to_storage(&IngestFileRequest {
                op_group_id: "ing-1",
                host_id: "pc-1",
                dst_storage_id: "hot_1",
                expected_dst_root: Some(&dst_dir),
                dst_rel_path: "2026/IMG_100.JPG",
                src_path: &src_file,
                scan_run_id: run_id,
                media_kind: MediaKind::Image,
                format: "jpg",
                metadata: None,
                identity_req: IdentityRequirement::AllowUnregistered,
                dry_run: false,
            })
            .unwrap();
        assert!(!real.skipped_duplicate);
        assert!(src_file.exists(), "source file must never be deleted");
        assert!(dst_dir.join("2026/IMG_100.JPG").exists());
        assert_eq!(db.count_live_assets().unwrap(), 1);
        assert_eq!(db.count_pending_journal().unwrap(), 0);
        assert!(db.verify_journal_pending_consistency().unwrap().is_consistent());

        // 3. Re-ingesting the same file skips as duplicate without creating a second Asset!
        let dup = db
            .ingest_file_to_storage(&IngestFileRequest {
                op_group_id: "ing-dup",
                host_id: "pc-1",
                dst_storage_id: "hot_1",
                expected_dst_root: None,
                dst_rel_path: "2026/IMG_100_copy.JPG",
                src_path: &src_file,
                scan_run_id: run_id,
                media_kind: MediaKind::Image,
                format: "jpg",
                metadata: None,
                identity_req: IdentityRequirement::AllowUnregistered,
                dry_run: false,
            })
            .unwrap();
        assert!(dup.skipped_duplicate);
        assert!(!dst_dir.join("2026/IMG_100_copy.JPG").exists());
        assert_eq!(db.count_live_assets().unwrap(), 1);

        // 4. Differing content at destination MUST be refused (never overwrite)!
        let src_other = src_dir.join("IMG_OTHER.JPG");
        fs::write(&src_other, b"completely-different-photo-bytes").unwrap();
        assert!(db
            .ingest_file_to_storage(&IngestFileRequest {
                op_group_id: "ing-conflict",
                host_id: "pc-1",
                dst_storage_id: "hot_1",
                expected_dst_root: None,
                dst_rel_path: "2026/IMG_100.JPG",
                src_path: &src_other,
                scan_run_id: run_id,
                media_kind: MediaKind::Image,
                format: "jpg",
                metadata: None,
                identity_req: IdentityRequirement::AllowUnregistered,
                dry_run: false,
            })
            .is_err());
        assert_eq!(
            fs::read(dst_dir.join("2026/IMG_100.JPG")).unwrap(),
            b"original-photo-bytes-100"
        );
        assert!(src_other.exists());

        // 5. Read-only storage MUST be refused Fail Closed (in BOTH dry_run and real mode)!
        for dry_flag in [true, false] {
            assert!(db
                .ingest_file_to_storage(&IngestFileRequest {
                    op_group_id: "ing-ro",
                    host_id: "pc-1",
                    dst_storage_id: "ro_1",
                    expected_dst_root: Some(&ro_dir),
                    dst_rel_path: "2026/IMG_OTHER.JPG",
                    src_path: &src_other,
                    scan_run_id: run_id,
                    media_kind: MediaKind::Image,
                    format: "jpg",
                    metadata: None,
                    identity_req: IdentityRequirement::AllowUnregistered,
                    dry_run: dry_flag,
                })
                .is_err());
        }
        assert!(!ro_dir.join("2026").exists());

        // 6. Mid-flight DB failure preserves original source AND records 'failed' journal for recovery!
        db.conn()
            .execute_batch(
                "CREATE TEMP TRIGGER fail_ingest_files BEFORE INSERT ON files
                 BEGIN SELECT RAISE(ABORT, 'simulated mid-ingest DB failure'); END;",
            )
            .unwrap();
        assert!(db
            .ingest_file_to_storage(&IngestFileRequest {
                op_group_id: "ing-fail",
                host_id: "pc-1",
                dst_storage_id: "hot_1",
                expected_dst_root: None,
                dst_rel_path: "2026/IMG_FAIL.JPG",
                src_path: &src_other,
                scan_run_id: run_id,
                media_kind: MediaKind::Image,
                format: "jpg",
                metadata: None,
                identity_req: IdentityRequirement::AllowUnregistered,
                dry_run: false,
            })
            .is_err());
        assert!(src_other.exists(), "source must be preserved on mid-flight failure");
        assert_eq!(db.list_failed_journal_ids_by_group("ing-fail").unwrap().len(), 1);
        assert_eq!(db.count_pending_journal().unwrap(), 0);
        assert!(db.verify_journal_pending_consistency().unwrap().is_consistent());
    }

    #[test]
    fn review_p1_1_ingest_enforces_live_host_mount_root_and_authorizes_dry_run_before_mkdir() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("sd");
        let registered_dir = dir.path().join("registered");
        let other_dir = dir.path().join("other");
        let offline_dir = dir.path().join("offline_missing");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&registered_dir).unwrap();
        fs::create_dir_all(&other_dir).unwrap();
        let src_file = src_dir.join("x.jpg");
        fs::write(&src_file, b"photo-x").unwrap();

        let db = V11Database::create_in_memory().unwrap();
        seed_host(&db, "pc-1");
        let sk_hot = seed_storage(&db, "hot", "hot", "managed");
        let sk_off = seed_storage(&db, "off_hot", "hot", "managed");
        seed_online_probe(&db, sk_hot, "pc-1", registered_dir.to_str().unwrap());
        seed_online_probe(&db, sk_off, "pc-1", offline_dir.to_str().unwrap());
        let run_id = db.start_scan_run("hot", "ingest").unwrap();

        // 1. Mismatched expected_dst_root ('other' != 'registered') MUST be refused in BOTH dry_run and real!
        for dry_flag in [true, false] {
            let err = db
                .ingest_file_to_storage(&IngestFileRequest {
                    op_group_id: "ing-wrong-root",
                    host_id: "pc-1",
                    dst_storage_id: "hot",
                    expected_dst_root: Some(&other_dir),
                    dst_rel_path: "2026/x.jpg",
                    src_path: &src_file,
                    scan_run_id: run_id,
                    media_kind: MediaKind::Image,
                    format: "jpg",
                    metadata: None,
                    identity_req: IdentityRequirement::AllowUnregistered,
                    dry_run: dry_flag,
                })
                .unwrap_err()
                .to_string();
            assert!(err.contains("does not match verified mount root"), "got: {err}");
        }
        assert!(!other_dir.join("2026").exists());
        assert!(!registered_dir.join("2026").exists());
        assert_eq!(db.count_live_assets().unwrap(), 0);

        // 2. Offline storage (mount root does not exist on disk) MUST be refused in BOTH dry_run and real
        //    BEFORE creating any directory!
        for dry_flag in [true, false] {
            assert!(db
                .ingest_file_to_storage(&IngestFileRequest {
                    op_group_id: "ing-offline",
                    host_id: "pc-1",
                    dst_storage_id: "off_hot",
                    expected_dst_root: None,
                    dst_rel_path: "2026/x.jpg",
                    src_path: &src_file,
                    scan_run_id: run_id,
                    media_kind: MediaKind::Image,
                    format: "jpg",
                    metadata: None,
                    identity_req: IdentityRequirement::AllowUnregistered,
                    dry_run: dry_flag,
                })
                .is_err());
        }
        assert!(!offline_dir.exists());
    }

    #[test]
    fn review_p1_2_ingest_concurrent_different_destination_fails_closed_with_actual_hash() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("sd");
        let dst_dir = dir.path().join("hot_vault");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();

        let src_file = src_dir.join("abc.jpg");
        fs::write(&src_file, b"abc").unwrap();

        let db = V11Database::create_in_memory().unwrap();
        seed_host(&db, "pc-1");
        let sk_hot = seed_storage(&db, "hot_1", "hot", "managed");
        seed_online_probe(&db, sk_hot, "pc-1", dst_dir.to_str().unwrap());
        let run_id = db.start_scan_run("hot_1", "ingest").unwrap();

        // Simulate another process writing DIFFERENT content ("xyz") to dst_path RIGHT AFTER
        // pre-check & Planned journal, before copy_res checks dst_path.try_exists().
        let req = IngestFileRequest {
            op_group_id: "ing-race",
            host_id: "pc-1",
            dst_storage_id: "hot_1",
            expected_dst_root: Some(&dst_dir),
            dst_rel_path: "2026/race.jpg",
            src_path: &src_file,
            scan_run_id: run_id,
            media_kind: MediaKind::Image,
            format: "jpg",
            metadata: None,
            identity_req: IdentityRequirement::AllowUnregistered,
            dry_run: false,
        };
        let err = db
            .ingest_file_to_storage_inner(
                &req,
                Some(|dst_path: &Path| {
                    fs::create_dir_all(dst_path.parent().unwrap()).unwrap();
                    fs::write(dst_path, b"xyz").unwrap();
                }),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("differing content"), "got: {err}");

        // Disk file MUST remain "xyz" untouched, DB MUST have 0 files/assets,
        // and journal MUST be 'failed' with actual_hash == hash("xyz")!
        assert_eq!(fs::read(dst_dir.join("2026/race.jpg")).unwrap(), b"xyz");
        assert_eq!(db.count_live_assets().unwrap(), 0);
        let (_, xyz_hash) = hash_file_blake3(&dst_dir.join("2026/race.jpg")).unwrap();
        let failed_ids = db.list_failed_journal_ids_by_group("ing-race").unwrap();
        assert_eq!(failed_ids.len(), 1);
        let jrow = db.get_journal_entry(failed_ids[0]).unwrap().unwrap();
        assert_eq!(jrow.state, "failed");
        assert_eq!(jrow.actual_hash.as_deref(), Some(xyz_hash.as_str()));
        assert_eq!(db.count_pending_journal().unwrap(), 0);
    }

    #[test]
    fn review_p1_3_mark_unseen_rejects_unknown_other_storage_and_ineligible_scan_run_ids() {
        let db = V11Database::create_in_memory().unwrap();
        seed_host(&db, "pc-1");
        let sk_a = seed_storage(&db, "hot_a", "hot", "managed");
        let sk_b = seed_storage(&db, "hot_b", "hot", "managed");
        seed_online_probe(&db, sk_a, "pc-1", "D:/HotA");
        seed_online_probe(&db, sk_b, "pc-1", "D:/HotB");

        let run_a = db.start_scan_run("hot_a", "full").unwrap();
        let run_b = db.start_scan_run("hot_b", "full").unwrap();

        db.upsert_scanned_batch(
            &[file_input(
                "hot_a",
                "2026/a.jpg",
                "a.jpg",
                "a",
                ".jpg",
                MediaKind::Image,
                "jpg",
                FileRole::Original,
                "hash_a_1111111111",
                1000,
                None,
            )],
            run_a,
        )
        .unwrap();

        let run_a_ingest = db.start_scan_run("hot_a", "ingest").unwrap();

        // 1. Unknown scan_run_id -> refused!
        assert!(db.mark_unseen_as_missing("hot_a", "pc-1", 999_999).is_err());
        // 2. Scan run belonging to ANOTHER storage (hot_b) -> refused!
        assert!(db.mark_unseen_as_missing("hot_a", "pc-1", run_b).is_err());
        // 3. Ineligible mode ('ingest') on hot_a -> refused!
        assert!(db.mark_unseen_as_missing("hot_a", "pc-1", run_a_ingest).is_err());

        // Present file on hot_a MUST remain 'present'!
        assert_eq!(db.scan_file_count("hot_a").unwrap(), 1);
    }

    #[test]
    fn review_p1_4_pair_raw_jpeg_never_transitively_merges_distinct_raws_via_shared_jpeg_across_reruns() {
        let db = V11Database::create_in_memory().unwrap();
        seed_host(&db, "pc-1");
        let sk_hot = seed_storage(&db, "hot_1", "hot", "managed");
        seed_online_probe(&db, sk_hot, "pc-1", "D:/Hot");
        let run1 = db.start_scan_run("hot_1", "full").unwrap();

        // Two distinct RAWs in a/ and b/ sharing the EXACT SAME JPEG content hash!
        let batch = vec![
            file_input(
                "hot_1",
                "a/x.cr3",
                "x.cr3",
                "x",
                ".cr3",
                MediaKind::Raw,
                "cr3",
                FileRole::Original,
                "raw_a_1111111111",
                5000,
                None,
            ),
            file_input(
                "hot_1",
                "b/x.cr3",
                "x.cr3",
                "x",
                ".cr3",
                MediaKind::Raw,
                "cr3",
                FileRole::Original,
                "raw_b_2222222222",
                5100,
                None,
            ),
            file_input(
                "hot_1",
                "a/x.jpg",
                "x.jpg",
                "x",
                ".jpg",
                MediaKind::Image,
                "jpg",
                FileRole::Original,
                "shared_jpg_33333",
                1200,
                None,
            ),
            file_input(
                "hot_1",
                "b/x.jpg",
                "x.jpg",
                "x",
                ".jpg",
                MediaKind::Image,
                "jpg",
                FileRole::Original,
                "shared_jpg_33333",
                1200,
                None,
            ),
        ];
        db.upsert_scanned_batch(&batch, run1).unwrap();
        assert_eq!(db.count_live_assets().unwrap(), 3); // raw_a, raw_b, shared_jpg

        let before_assets = db.list_live_assets().unwrap();
        let before_public_ids: Vec<String> = before_assets.iter().map(|a| a.public_id.clone()).collect();

        // Run pair_raw_jpeg_assets TWICE: shared JPEG has 2 distinct RAW partners -> MUST skip on BOTH runs!
        let p1 = db.pair_raw_jpeg_assets("hot_1").unwrap();
        assert_eq!(p1.pairs_merged, 0);
        assert!(p1.ambiguous_skipped >= 2);
        let p2 = db.pair_raw_jpeg_assets("hot_1").unwrap();
        assert_eq!(p2.pairs_merged, 0);
        assert!(p2.ambiguous_skipped >= 2);

        // Both RAWs and shared JPEG keep their exact original Asset IDs and public_ids!
        assert_eq!(db.count_live_assets().unwrap(), 3);
        let after_public_ids: Vec<String> = db
            .list_live_assets()
            .unwrap()
            .into_iter()
            .map(|a| a.public_id)
            .collect();
        assert_eq!(before_public_ids, after_public_ids);
    }

    #[test]
    fn rereview_p1_1_mark_unseen_rejects_stale_scan_run_and_preserves_newer_scan_files() {
        let db = V11Database::create_in_memory().unwrap();
        seed_host(&db, "pc-1");
        let sk_hot = seed_storage(&db, "hot_1", "hot", "managed");
        seed_online_probe(&db, sk_hot, "pc-1", "D:/Hot");

        // Start full scan A and register 2 files.
        let run_a = db.start_scan_run("hot_1", "full").unwrap();
        db.upsert_scanned_batch(
            &[
                file_input(
                    "hot_1",
                    "2026/a1.jpg",
                    "a1.jpg",
                    "a1",
                    ".jpg",
                    MediaKind::Image,
                    "jpg",
                    FileRole::Original,
                    "hash_a1_11111111",
                    1000,
                    None,
                ),
                file_input(
                    "hot_1",
                    "2026/a2.jpg",
                    "a2.jpg",
                    "a2",
                    ".jpg",
                    MediaKind::Image,
                    "jpg",
                    FileRole::Original,
                    "hash_a2_22222222",
                    1100,
                    None,
                ),
            ],
            run_a,
        )
        .unwrap();

        // Start newer full scan B on the SAME storage and register 2 additional files.
        let run_b = db.start_scan_run("hot_1", "full").unwrap();
        db.upsert_scanned_batch(
            &[
                file_input(
                    "hot_1",
                    "2026/b1.jpg",
                    "b1.jpg",
                    "b1",
                    ".jpg",
                    MediaKind::Image,
                    "jpg",
                    FileRole::Original,
                    "hash_b1_33333333",
                    1200,
                    None,
                ),
                file_input(
                    "hot_1",
                    "2026/b2.jpg",
                    "b2.jpg",
                    "b2",
                    ".jpg",
                    MediaKind::Image,
                    "jpg",
                    FileRole::Original,
                    "hash_b2_44444444",
                    1300,
                    None,
                ),
            ],
            run_b,
        )
        .unwrap();

        // Delayed missing-detection using stale scan_run A MUST be rejected Fail Closed!
        let err = db
            .mark_unseen_as_missing("hot_1", "pc-1", run_a)
            .unwrap_err()
            .to_string();
        assert!(err.contains("superseded"), "got: {err}");

        // Files registered by scan B (and scan A) MUST remain 'present'!
        assert_eq!(db.scan_file_count("hot_1").unwrap(), 4);
        let b_present: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM files
                 WHERE storage_key = ?1
                   AND rel_path IN ('2026/b1.jpg', '2026/b2.jpg')
                   AND presence = 'present'",
                params![sk_hot],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(b_present, 2);
    }

    #[test]
    fn rereview_p1_2_pair_raw_jpeg_skips_staged_second_jpeg_when_raw_asset_already_has_jpeg() {
        let db = V11Database::create_in_memory().unwrap();
        seed_host(&db, "pc-1");
        let sk_hot = seed_storage(&db, "hot_1", "hot", "managed");
        seed_online_probe(&db, sk_hot, "pc-1", "D:/Hot");

        // Stage 1: register a/x.cr3 + a/x.jpg and pair them.
        let run1 = db.start_scan_run("hot_1", "full").unwrap();
        db.upsert_scanned_batch(
            &[
                file_input(
                    "hot_1",
                    "a/x.cr3",
                    "x.cr3",
                    "x",
                    ".cr3",
                    MediaKind::Raw,
                    "cr3",
                    FileRole::Original,
                    "same_raw_11111111",
                    5000,
                    None,
                ),
                file_input(
                    "hot_1",
                    "a/x.jpg",
                    "x.jpg",
                    "x",
                    ".jpg",
                    MediaKind::Image,
                    "jpg",
                    FileRole::Original,
                    "jpg_a_2222222222",
                    1200,
                    None,
                ),
            ],
            run1,
        )
        .unwrap();
        let p1 = db.pair_raw_jpeg_assets("hot_1").unwrap();
        assert_eq!(p1.pairs_merged, 1);
        assert_eq!(db.count_live_assets().unwrap(), 1);

        // Stage 2: add b/x.cr3 (SAME RAW hash) + b/x.jpg (DIFFERENT JPEG hash).
        let run2 = db.start_scan_run("hot_1", "incremental").unwrap();
        db.upsert_scanned_batch(
            &[
                file_input(
                    "hot_1",
                    "b/x.cr3",
                    "x.cr3",
                    "x",
                    ".cr3",
                    MediaKind::Raw,
                    "cr3",
                    FileRole::Original,
                    "same_raw_11111111",
                    5000,
                    None,
                ),
                file_input(
                    "hot_1",
                    "b/x.jpg",
                    "x.jpg",
                    "x",
                    ".jpg",
                    MediaKind::Image,
                    "jpg",
                    FileRole::Original,
                    "jpg_b_3333333333",
                    1300,
                    None,
                ),
            ],
            run2,
        )
        .unwrap();
        assert_eq!(db.count_live_assets().unwrap(), 2);

        let before_assets = db.list_live_assets().unwrap();
        let before_public_ids: Vec<String> =
            before_assets.iter().map(|a| a.public_id.clone()).collect();
        let b_jpg_aid: i64 = db
            .conn
            .query_row(
                "SELECT asset_id FROM files WHERE storage_key = ?1 AND rel_path = 'b/x.jpg'",
                params![sk_hot],
                |r| r.get(0),
            )
            .unwrap();
        let b_jpg_pub: String = db
            .conn
            .query_row(
                "SELECT public_id FROM assets WHERE id = ?1",
                params![b_jpg_aid],
                |r| r.get(0),
            )
            .unwrap();

        // Run pair_raw_jpeg_assets TWICE: RAW Asset already owns a/x.jpg -> MUST skip b/x.jpg!
        let p2 = db.pair_raw_jpeg_assets("hot_1").unwrap();
        assert_eq!(p2.pairs_merged, 0);
        assert_eq!(p2.ambiguous_skipped, 1);
        let p3 = db.pair_raw_jpeg_assets("hot_1").unwrap();
        assert_eq!(p3.pairs_merged, 0);
        assert_eq!(p3.ambiguous_skipped, 1);

        // Existing pair and b/x.jpg MUST keep independent Assets, public_ids, and no redirect for b/x.jpg!
        assert_eq!(db.count_live_assets().unwrap(), 2);
        let after_public_ids: Vec<String> = db
            .list_live_assets()
            .unwrap()
            .into_iter()
            .map(|a| a.public_id)
            .collect();
        assert_eq!(before_public_ids, after_public_ids);
        let b_jpg_aid_after: i64 = db
            .conn
            .query_row(
                "SELECT asset_id FROM files WHERE storage_key = ?1 AND rel_path = 'b/x.jpg'",
                params![sk_hot],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(b_jpg_aid_after, b_jpg_aid);
        let redirected: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM asset_redirects WHERE public_id = ?1",
                params![b_jpg_pub],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(redirected, 0);
    }

    #[test]
    fn rereview2_p1_stale_scan_touch_and_upsert_rejected_so_latest_scan_never_marks_present_as_missing()
    {
        let db = V11Database::create_in_memory().unwrap();
        seed_host(&db, "pc-1");
        let sk_hot = seed_storage(&db, "hot_1", "hot", "managed");
        seed_online_probe(&db, sk_hot, "pc-1", "D:/Hot");

        // 1. Register x.jpg in initial scan #1.
        let run_init = db.start_scan_run("hot_1", "full").unwrap();
        let x_item = file_input(
            "hot_1",
            "2026/x.jpg",
            "x.jpg",
            "x",
            ".jpg",
            MediaKind::Image,
            "jpg",
            FileRole::Original,
            "hash_x_1111111111",
            1000,
            None,
        );
        db.upsert_scanned_batch(std::slice::from_ref(&x_item), run_init)
            .unwrap();
        let (file_id, orig_content_id, orig_asset_id): (i64, i64, i64) = db
            .conn
            .query_row(
                "SELECT id, content_id, asset_id FROM files
                 WHERE storage_key = ?1 AND rel_path = '2026/x.jpg'",
                params![sk_hot],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();

        // 2. Start full scan A (id 2) and then newer full scan B (id 3).
        let run_a = db.start_scan_run("hot_1", "full").unwrap();
        let run_b = db.start_scan_run("hot_1", "full").unwrap();
        assert!(run_b > run_a);

        // 3. Scan B touches x.jpg as unchanged -> last_seen_scan_id becomes run_b.
        db.touch_unchanged_files(&[file_id], run_b).unwrap();

        // 4a. Delayed touch_unchanged_files from stale scan A MUST be rejected!
        let err_touch = db
            .touch_unchanged_files(&[file_id], run_a)
            .unwrap_err()
            .to_string();
        assert!(err_touch.contains("superseded"), "got: {err_touch}");

        // 4b. Delayed upsert_scanned_batch from stale scan A (both same content and older/different
        //     content) MUST be rejected completely without reverting last_seen_scan_id, content, or asset!
        let err_upsert_same = db
            .upsert_scanned_batch(std::slice::from_ref(&x_item), run_a)
            .unwrap_err()
            .to_string();
        assert!(
            err_upsert_same.contains("superseded"),
            "got: {err_upsert_same}"
        );

        let stale_other_item = file_input(
            "hot_1",
            "2026/x.jpg",
            "x.jpg",
            "x",
            ".jpg",
            MediaKind::Image,
            "jpg",
            FileRole::Original,
            "stale_old_hash_999",
            999,
            None,
        );
        let err_upsert_diff = db
            .upsert_scanned_batch(&[stale_other_item], run_a)
            .unwrap_err()
            .to_string();
        assert!(
            err_upsert_diff.contains("superseded"),
            "got: {err_upsert_diff}"
        );

        // Verify file row still reflects scan B and original content/asset untouched.
        let (seen_id, cid_after, aid_after): (i64, i64, i64) = db
            .conn
            .query_row(
                "SELECT last_seen_scan_id, content_id, asset_id FROM files WHERE id = ?1",
                params![file_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(seen_id, run_b);
        assert_eq!(cid_after, orig_content_id);
        assert_eq!(aid_after, orig_asset_id);

        // 5. Latest scan B runs mark_unseen_as_missing -> MUST mark 0 files and keep x.jpg 'present'!
        let marked = db.mark_unseen_as_missing("hot_1", "pc-1", run_b).unwrap();
        assert_eq!(marked, 0);
        assert_eq!(db.scan_file_count("hot_1").unwrap(), 1);
    }
}
