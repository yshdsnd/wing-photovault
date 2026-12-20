use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;

use serde::Serialize;
use uuid::Uuid;
use wing_photovault_core::hashing::hash_file;
use wing_photovault_core::model::{FileRole, HashAlgorithm, MediaKind};

use crate::error::{DbError, DbResult};
use crate::model::{JournalEntryInput, JournalOpType, JournalState, UpsertFileInput};
use crate::repo::retention::{
    ensure_path_not_reserved_by_retained, ensure_physical_path_not_aliased_to_retained,
};
use crate::repo::storage::{
    require_storage_key, validate_safe_rel_path, IdentityRequirement, StoragePolicy,
};
use crate::repo::time::now_utc_ns;
use crate::Database;

/// Request for safely ingesting a source file into a managed destination storage.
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

/// Outcome of `Database::ingest_file_to_storage`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IngestFileOutcome {
    pub dry_run: bool,
    pub skipped_duplicate: bool,
    pub journal_id: Option<i64>,
    pub hash_hex: String,
    pub byte_size: u64,
}

pub(super) fn hash_file_blake3(path: &Path) -> DbResult<(u64, String)> {
    let out = hash_file(path, HashAlgorithm::Blake3, false)
        .map_err(|e| DbError::InvalidInput(format!("failed to hash '{}': {e}", path.display())))?;
    Ok((out.bytes_read, out.hash_hex))
}

impl Database {
    // -----------------------------------------------------------------------
    // Safe Ingest Copy with Journal + Flush + Hash Verification
    // -----------------------------------------------------------------------

    /// Safely copy `req.src_path` into the live-verified mount root of `req.dst_storage_id`
    /// on `req.host_id` at `req.dst_rel_path` and register it in the catalog.
    ///
    /// Safety invariants enforced:
    /// - Uses D3a `verify_live_for_operation` (`StoragePolicy::ManagedWrite`) BEFORE creating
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

    pub(super) fn ingest_file_to_storage_inner<F>(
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
            StoragePolicy::ManagedWrite,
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

        let dst_sk = require_storage_key(&self.conn, req.dst_storage_id)?;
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

            // 4. Register in catalog.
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
