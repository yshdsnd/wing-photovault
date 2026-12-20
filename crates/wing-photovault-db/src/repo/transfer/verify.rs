use rusqlite::{params, Transaction, TransactionBehavior};
use serde::Serialize;
use wing_photovault_core::model::HashAlgorithm;

use super::VerifyFileHook;
use crate::database::Database;
use crate::error::{DbError, DbResult};
use crate::repo::assets::bump_catalog_generation;
use crate::repo::escape_like_prefix_dir;
use crate::repo::file_ops::{hash_file_with_algo, parse_hash_algo, ExpectedMount};
use crate::repo::storage::{
    ensure_path_contained_in_root, IdentityRequirement, StoragePolicy,
};
use crate::repo::time::now_utc_ns;

/// Request for host-verified integrity verification on a storage.
#[derive(Debug, Clone)]
pub struct VerifyStorageRequest<'a> {
    pub host_id: &'a str,
    pub storage_id: &'a str,
    pub path_prefix: Option<&'a str>,
    pub older_than_ns: Option<i64>,
    pub limit: Option<usize>,
    /// When `true` (and `dry_run == false`), confirmed missing/corrupted files on an online,
    /// volume-verified storage are marked `missing` / `corrupted` in `files`.
    pub mark_anomalies: bool,
    pub identity_req: IdentityRequirement,
    pub dry_run: bool,
}

/// Per-file anomaly recorded during verification (only when storage remained online & verified).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VerifyAnomaly {
    pub file_id: i64,
    pub rel_path: String,
    pub kind: String, // "missing" | "corrupted"
    pub expected_hash: String,
    pub actual_hash: Option<String>,
    pub expected_size: u64,
    pub actual_size: Option<u64>,
}

/// Summary report of integrity verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VerifyReport {
    pub dry_run: bool,
    pub checked: u64,
    pub verified_ok: u64,
    pub missing: u64,
    pub corrupted: u64,
    pub anomalies: Vec<VerifyAnomaly>,
}

impl Database {
    /// Verify file integrity on a host-verified storage (`ReadSource` policy).
    ///
    /// - Rejects offline, unmounted, or volume-mismatched storages Fail Closed without marking any
    ///   file `missing` or `corrupted`.
    /// - Re-verifies the live mount right before checking each file (and immediately if a file
    ///   appears missing or unreadable) so a mid-run disconnect or drive swap aborts safely
    ///   without falsely marking files `missing` / `corrupted`.
    /// - `dry_run = true` performs ZERO DB mutations (including `mount_probe` and `files`).
    pub fn verify_storage_files(
        &self,
        req: &VerifyStorageRequest<'_>,
    ) -> DbResult<VerifyReport> {
        self.verify_storage_files_inner(req, None)
    }

    pub(super) fn verify_storage_files_inner(
        &self,
        req: &VerifyStorageRequest<'_>,
        before_file_hook: Option<VerifyFileHook<'_>>,
    ) -> DbResult<VerifyReport> {
        #[derive(Debug, Clone)]
        struct VerifyCandidateSnapshot {
            file_id: i64,
            storage_key: i64,
            rel_path: String,
            content_id: i64,
            byte_size: u64,
            mtime_ns: i64,
            updated_at: i64,
            hash_algo: HashAlgorithm,
            expected_hash: String,
        }

        enum VerifyItemOutcome {
            Ok(VerifyCandidateSnapshot),
            Missing(VerifyCandidateSnapshot, VerifyAnomaly),
            Corrupted(VerifyCandidateSnapshot, VerifyAnomaly),
        }

        fn is_candidate_unchanged(
            conn: &rusqlite::Connection,
            item: &VerifyCandidateSnapshot,
        ) -> DbResult<bool> {
            let ok: bool = conn.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM files
                    WHERE id = ?1
                      AND storage_key = ?2
                      AND rel_path = ?3
                      AND content_id = ?4
                      AND byte_size = ?5
                      AND mtime_ns = ?6
                      AND updated_at = ?7
                      AND presence = 'present'
                      AND role NOT IN ('deleted', 'trashed', 'quarantined')
                 )",
                params![
                    item.file_id,
                    item.storage_key,
                    item.rel_path,
                    item.content_id,
                    item.byte_size as i64,
                    item.mtime_ns,
                    item.updated_at,
                ],
                |r| r.get(0),
            )?;
            Ok(ok)
        }

        // 1. Live host-scoped authorization BEFORE reading or mutating anything.
        let assess = self.verify_live_for_operation(
            req.storage_id,
            req.host_id,
            StoragePolicy::ReadSource,
            req.identity_req,
            false,
            req.dry_run,
        )?;
        let root = assess.root_path.ok_or_else(|| {
            DbError::InvalidInput(format!(
                "verified storage '{}' has no mount root on host '{}'",
                req.storage_id, req.host_id
            ))
        })?;
        let sk = assess.storage.storage_key;
        let expected_mount = ExpectedMount {
            storage_id: req.storage_id.to_string(),
            root_path: root.clone(),
            expected_volume_id: assess.storage.volume_id.clone(),
        };

        // Capture full candidate snapshot including `storage_key`, `content_id`, `byte_size`,
        // `mtime_ns`, and `updated_at` so concurrent moves or rescan replacements are detected.
        let mut sql = String::from(
            "SELECT f.id, f.storage_key, f.rel_path, f.content_id,
                    f.byte_size, f.mtime_ns, f.updated_at, c.hash_algo, c.hash_hex
             FROM files f
             JOIN contents c ON c.id = f.content_id
             WHERE f.storage_key = ?
               AND f.presence = 'present'
               AND f.content_id IS NOT NULL
               AND f.role NOT IN ('deleted', 'trashed', 'quarantined')",
        );
        let mut binds: Vec<rusqlite::types::Value> = vec![sk.into()];
        if let Some(raw_prefix) = req.path_prefix {
            let norm = raw_prefix.replace('\\', "/");
            let trimmed = norm.trim_matches('/');
            if !trimmed.is_empty() {
                let like_dir = escape_like_prefix_dir(trimmed);
                sql.push_str(
                    " AND (LOWER(f.rel_path) = LOWER(?) OR LOWER(f.rel_path) LIKE LOWER(?) ESCAPE '\\')",
                );
                binds.push(trimmed.to_string().into());
                binds.push(like_dir.into());
            }
        }
        if let Some(cutoff) = req.older_than_ns {
            sql.push_str(" AND (f.last_verified_at IS NULL OR f.last_verified_at < ?)");
            binds.push(cutoff.into());
        }
        sql.push_str(
            " ORDER BY CASE WHEN f.last_verified_at IS NULL THEN 0 ELSE 1 END,
                       f.last_verified_at ASC, f.id ASC",
        );
        if let Some(lim) = req.limit {
            if lim > 0 {
                sql.push_str(" LIMIT ?");
                binds.push((lim as i64).into());
            }
        }
        let mut candidates = Vec::new();
        {
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(binds), |r| {
                Ok(VerifyCandidateSnapshot {
                    file_id: r.get(0)?,
                    storage_key: r.get(1)?,
                    rel_path: r.get(2)?,
                    content_id: r.get(3)?,
                    byte_size: r.get::<_, i64>(4)?.max(0) as u64,
                    mtime_ns: r.get(5)?,
                    updated_at: r.get(6)?,
                    hash_algo: parse_hash_algo(&r.get::<_, String>(7)?),
                    expected_hash: r.get(8)?,
                })
            })?;
            for row in rows {
                candidates.push(row?);
            }
        }

        let mut outcomes: Vec<VerifyItemOutcome> = Vec::with_capacity(candidates.len());

        for (idx, item) in candidates.iter().enumerate() {
            if let Some(hook) = before_file_hook {
                hook(idx, &root);
            }

            // Re-verify live mount & expected root/volume right before checking each file so
            // mid-run disconnects, root changes, or volume swaps NEVER produce false anomalies!
            self.reverify_expected_mount_live(
                &expected_mount,
                req.host_id,
                StoragePolicy::ReadSource,
                req.identity_req,
                false,
                req.dry_run,
            )?;

            // Discard stale candidate immediately if it already moved or was replaced in catalog.
            if !is_candidate_unchanged(&self.conn, item)? {
                continue;
            }

            // Validate DB-sourced rel_path and ensure no symlink/reparse escape outside approved root.
            let full_path = ensure_path_contained_in_root(&root, &item.rel_path, false)?;
            let exists = match full_path.try_exists() {
                Ok(v) => v,
                Err(io_err) => {
                    self.reverify_expected_mount_live(
                        &expected_mount,
                        req.host_id,
                        StoragePolicy::ReadSource,
                        req.identity_req,
                        false,
                        req.dry_run,
                    )?;
                    return Err(io_err.into());
                }
            };

            if !exists {
                // Double-check storage root & volume are STILL unchanged before classifying `missing`.
                self.reverify_expected_mount_live(
                    &expected_mount,
                    req.host_id,
                    StoragePolicy::ReadSource,
                    req.identity_req,
                    false,
                    req.dry_run,
                )?;
                outcomes.push(VerifyItemOutcome::Missing(
                    item.clone(),
                    VerifyAnomaly {
                        file_id: item.file_id,
                        rel_path: item.rel_path.clone(),
                        kind: "missing".to_string(),
                        expected_hash: item.expected_hash.clone(),
                        actual_hash: None,
                        expected_size: item.byte_size,
                        actual_size: None,
                    },
                ));
                continue;
            }

            let (actual_size, actual_hash) = match hash_file_with_algo(&full_path, item.hash_algo) {
                Ok(v) => v,
                Err(hash_err) => {
                    self.reverify_expected_mount_live(
                        &expected_mount,
                        req.host_id,
                        StoragePolicy::ReadSource,
                        req.identity_req,
                        false,
                        req.dry_run,
                    )?;
                    return Err(hash_err);
                }
            };

            if actual_size == item.byte_size && actual_hash == item.expected_hash {
                outcomes.push(VerifyItemOutcome::Ok(item.clone()));
            } else {
                // Re-check storage root & volume before classifying `corrupted` (e.g., drive swapped mid-read).
                self.reverify_expected_mount_live(
                    &expected_mount,
                    req.host_id,
                    StoragePolicy::ReadSource,
                    req.identity_req,
                    false,
                    req.dry_run,
                )?;
                outcomes.push(VerifyItemOutcome::Corrupted(
                    item.clone(),
                    VerifyAnomaly {
                        file_id: item.file_id,
                        rel_path: item.rel_path.clone(),
                        kind: "corrupted".to_string(),
                        expected_hash: item.expected_hash.clone(),
                        actual_hash: Some(actual_hash),
                        expected_size: item.byte_size,
                        actual_size: Some(actual_size),
                    },
                ));
            }
        }

        let mut report = VerifyReport {
            dry_run: req.dry_run,
            checked: 0,
            verified_ok: 0,
            missing: 0,
            corrupted: 0,
            anomalies: Vec::new(),
        };

        if outcomes.is_empty() {
            return Ok(report);
        }

        if req.dry_run {
            // Read-only staleness check: discard outcomes whose catalog row changed mid-run.
            for outcome in outcomes {
                match outcome {
                    VerifyItemOutcome::Ok(item) => {
                        if is_candidate_unchanged(&self.conn, &item)? {
                            report.checked += 1;
                            report.verified_ok += 1;
                        }
                    }
                    VerifyItemOutcome::Missing(item, anomaly) => {
                        if is_candidate_unchanged(&self.conn, &item)? {
                            report.checked += 1;
                            report.missing += 1;
                            report.anomalies.push(anomaly);
                        }
                    }
                    VerifyItemOutcome::Corrupted(item, anomaly) => {
                        if is_candidate_unchanged(&self.conn, &item)? {
                            report.checked += 1;
                            report.corrupted += 1;
                            report.anomalies.push(anomaly);
                        }
                    }
                }
            }
            return Ok(report);
        }

        let now = now_utc_ns()?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let mut mutated_presence = false;
        {
            let mut ok_stmt = tx.prepare_cached(
                "UPDATE files
                 SET last_verified_at = ?1, last_seen_at = ?1, updated_at = ?1
                 WHERE id = ?2
                   AND storage_key = ?3
                   AND rel_path = ?4
                   AND content_id = ?5
                   AND byte_size = ?6
                   AND mtime_ns = ?7
                   AND updated_at = ?8
                   AND presence = 'present'
                   AND role NOT IN ('deleted', 'trashed', 'quarantined')",
            )?;
            let mut missing_stmt = tx.prepare_cached(
                "UPDATE files
                 SET presence = 'missing', updated_at = ?1
                 WHERE id = ?2
                   AND storage_key = ?3
                   AND rel_path = ?4
                   AND content_id = ?5
                   AND byte_size = ?6
                   AND mtime_ns = ?7
                   AND updated_at = ?8
                   AND presence = 'present'
                   AND role NOT IN ('deleted', 'trashed', 'quarantined')",
            )?;
            let mut corrupted_stmt = tx.prepare_cached(
                "UPDATE files
                 SET presence = 'corrupted', updated_at = ?1
                 WHERE id = ?2
                   AND storage_key = ?3
                   AND rel_path = ?4
                   AND content_id = ?5
                   AND byte_size = ?6
                   AND mtime_ns = ?7
                   AND updated_at = ?8
                   AND presence = 'present'
                   AND role NOT IN ('deleted', 'trashed', 'quarantined')",
            )?;

            for outcome in outcomes {
                match outcome {
                    VerifyItemOutcome::Ok(item) => {
                        let affected = ok_stmt.execute(params![
                            now,
                            item.file_id,
                            item.storage_key,
                            item.rel_path,
                            item.content_id,
                            item.byte_size as i64,
                            item.mtime_ns,
                            item.updated_at,
                        ])?;
                        if affected == 1 {
                            report.checked += 1;
                            report.verified_ok += 1;
                        }
                    }
                    VerifyItemOutcome::Missing(item, anomaly) => {
                        let accepted = if req.mark_anomalies {
                            let affected = missing_stmt.execute(params![
                                now,
                                item.file_id,
                                item.storage_key,
                                item.rel_path,
                                item.content_id,
                                item.byte_size as i64,
                                item.mtime_ns,
                                item.updated_at,
                            ])?;
                            mutated_presence |= affected == 1;
                            affected == 1
                        } else {
                            is_candidate_unchanged(&tx, &item)?
                        };
                        if accepted {
                            report.checked += 1;
                            report.missing += 1;
                            report.anomalies.push(anomaly);
                        }
                    }
                    VerifyItemOutcome::Corrupted(item, anomaly) => {
                        let accepted = if req.mark_anomalies {
                            let affected = corrupted_stmt.execute(params![
                                now,
                                item.file_id,
                                item.storage_key,
                                item.rel_path,
                                item.content_id,
                                item.byte_size as i64,
                                item.mtime_ns,
                                item.updated_at,
                            ])?;
                            mutated_presence |= affected == 1;
                            affected == 1
                        } else {
                            is_candidate_unchanged(&tx, &item)?
                        };
                        if accepted {
                            report.checked += 1;
                            report.corrupted += 1;
                            report.anomalies.push(anomaly);
                        }
                    }
                }
            }
        }
        if mutated_presence {
            bump_catalog_generation(&tx)?;
        }
        tx.commit()?;

        Ok(report)
    }
}
