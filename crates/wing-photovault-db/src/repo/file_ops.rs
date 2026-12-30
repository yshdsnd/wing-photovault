//! Shared safe file staging, exclusive publishing, OS physical identity checks,
//! free-space verification, and live mount re-verification used by `transfer`,
//! `retention`, `retention_records`, and `recover`.
//!
//! Operation-specific safety decisions (such as whether a source file may be deleted,
//! last-copy guards, and recovery hold/commit rules) stay with each caller.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use uuid::Uuid;
use wing_photovault_core::hashing::hash_file;
use wing_photovault_core::model::HashAlgorithm;
use wing_photovault_core::platform::available_disk_bytes;

use crate::database::{Database, FileIdentity};
use crate::error::{DbError, DbResult};
use crate::repo::storage::{ensure_path_contained_in_root, IdentityRequirement, StoragePolicy};

pub(crate) fn split_rel_path_parts(rel_path: &str) -> (String, String, String) {
    let file_name = rel_path.rsplit('/').next().unwrap_or(rel_path).to_string();
    let (file_stem, ext) = match file_name.rfind('.') {
        Some(idx) if idx > 0 => (file_name[..idx].to_string(), file_name[idx..].to_string()),
        _ => (file_name.clone(), String::new()),
    };
    (file_name, file_stem, ext)
}

pub(crate) fn parse_hash_algo(raw: &str) -> HashAlgorithm {
    match raw {
        "sha256" => HashAlgorithm::Sha256,
        _ => HashAlgorithm::Blake3,
    }
}

pub(crate) fn hash_file_with_algo(path: &Path, algo: HashAlgorithm) -> DbResult<(u64, String)> {
    let out = hash_file(path, algo, false)
        .map_err(|e| DbError::InvalidInput(format!("failed to hash '{}': {e}", path.display())))?;
    Ok((out.bytes_read, out.hash_hex))
}

pub(crate) fn check_free_space(
    dst_root: &Path,
    dst_storage_id: &str,
    required_bytes: u64,
    min_free_bytes: u64,
    available_bytes_override: Option<u64>,
) -> DbResult<()> {
    let needed = required_bytes.saturating_add(min_free_bytes);
    let avail_opt = match available_bytes_override {
        Some(v) => Some(v),
        None => available_disk_bytes(dst_root),
    };
    match avail_opt {
        Some(avail) => {
            if avail < needed {
                return Err(DbError::InvalidInput(format!(
                    "insufficient free space on destination storage '{dst_storage_id}': available {avail} bytes < required {needed} bytes (file {required_bytes} + reserve {min_free_bytes})"
                )));
            }
            Ok(())
        }
        None => {
            if min_free_bytes > 0 {
                return Err(DbError::InvalidInput(format!(
                    "refusing write to '{dst_storage_id}': unable to determine available disk space while min_free_bytes ({min_free_bytes}) is enforced"
                )));
            }
            Ok(())
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ExpectedMount {
    pub(crate) storage_id: String,
    pub(crate) root_path: PathBuf,
    pub(crate) expected_volume_id: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct OwnedTmpFile {
    pub(crate) path: PathBuf,
    pub(crate) rel_path: String,
    pub(crate) identity: Option<FileIdentity>,
    /// Keeps the created temporary file descriptor open on Unix until publish/cleanup completes
    /// so the kernel cannot recycle its `(dev, ino)` if the path is externally unlinked and
    /// recreated. Closed immediately on Windows to avoid sharing/delete-pending conflicts.
    _inode_guard: Option<Arc<File>>,
}

pub(crate) fn make_owned_tmp_name(journal_id: i64) -> String {
    format!(".wingpv-tmp-{}-{}", journal_id, Uuid::now_v7())
}

pub(crate) fn make_tmp_rel_path(dst_rel_path: &str, tmp_name: &str) -> String {
    match dst_rel_path.rfind('/') {
        Some(idx) => format!("{}/{tmp_name}", &dst_rel_path[..idx]),
        None => tmp_name.to_string(),
    }
}

pub(crate) struct StreamCopyOutcome {
    pub(crate) created: bool,
    pub(crate) identity: Option<FileIdentity>,
    inode_guard: Option<Arc<File>>,
    pub(crate) result: DbResult<()>,
}

impl StreamCopyOutcome {
    pub(crate) fn owned_tmp(&self, path: PathBuf, rel_path: String) -> Option<OwnedTmpFile> {
        self.created.then(|| OwnedTmpFile {
            path,
            rel_path,
            identity: self.identity.clone(),
            _inode_guard: self.inode_guard.clone(),
        })
    }
}

/// Exclusively create `tmp_path` (`create_new(true)`), capture its OS physical file identity
/// BEFORE copying any payload, and stream-copy `src_path` into it.
///
/// Strictly distinguishes file creation (`created`) from OS identity acquisition (`identity`):
/// - If `create_new(true)` fails, `created == false` so an existing file at `tmp_path` is never
///   treated as our temporary file.
/// - If `create_new(true)` succeeds but OS identity cannot be obtained, aborts immediately BEFORE
///   copying with `created == true, identity == None` so the caller preserves the unverified file
///   and records `uncleaned_tmp` in `journal_history` without panicking.
pub(crate) fn stream_copy_to_tmp(
    src_path: &Path,
    tmp_path: &Path,
    force_identity_none: bool,
) -> StreamCopyOutcome {
    let mut src_f = match File::open(src_path) {
        Ok(f) => f,
        Err(e) => {
            return StreamCopyOutcome {
                created: false,
                identity: None,
                inode_guard: None,
                result: Err(e.into()),
            };
        }
    };
    let mut tmp_f = match OpenOptions::new().write(true).create_new(true).open(tmp_path) {
        Ok(f) => f,
        Err(e) => {
            return StreamCopyOutcome {
                created: false,
                identity: None,
                inode_guard: None,
                result: Err(e.into()),
            };
        }
    };
    let identity = if force_identity_none {
        None
    } else {
        FileIdentity::from_file(&tmp_f)
    };
    if identity.is_none() {
        return StreamCopyOutcome {
            created: true,
            identity: None,
            inode_guard: None,
            result: Err(DbError::InvalidInput(format!(
                "refusing copy: failed to obtain OS file identity for created temporary file '{}'",
                tmp_path.display()
            ))),
        };
    }

    let res = (|| -> DbResult<()> {
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = src_f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            tmp_f.write_all(&buf[..n])?;
        }
        tmp_f.sync_all()?;
        Ok(())
    })();
    #[cfg(unix)]
    let inode_guard = Some(Arc::new(tmp_f));
    #[cfg(not(unix))]
    let inode_guard = {
        drop(tmp_f);
        None
    };
    StreamCopyOutcome {
        created: true,
        identity,
        inode_guard,
        result: res,
    }
}

/// Remove `path` ONLY if it is a non-symlink/non-reparse regular file matching `expected_id`.
/// Returns `Ok(true)` if removed or already gone, `Ok(false)` if identity could not be verified
/// (file preserved), or `Err(e)` if removal itself failed.
fn remove_file_if_same_identity(
    path: &Path,
    expected_id: Option<&FileIdentity>,
) -> std::io::Result<bool> {
    let Some(exp) = expected_id else {
        return Ok(false);
    };
    let actual = match FileIdentity::from_regular_non_reparse_path(path) {
        Ok(id) => id,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(e),
    };
    if actual.as_ref() != Some(exp) {
        return Ok(false);
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e),
    }
}

/// Returns `true` if `a` and `b` both exist and refer to the exact same underlying physical file
/// (including NTFS hard links, case-only aliases, junctions, symlinks, and Unix `(dev, ino)`
/// hard links) using OS file identity comparison (`same_file::is_same_file`).
pub(crate) fn is_same_physical_file(a: &Path, b: &Path) -> DbResult<bool> {
    if !a.try_exists()? || !b.try_exists()? {
        return Ok(false);
    }
    Ok(same_file::is_same_file(a, b)?)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PublishOutcome {
    Published,
    AlreadyExists,
}

/// Helper to remove `tmp` after publishing or detecting `AlreadyExists`, failing closed (never
/// silently ignoring removal failure or identity mismatch) so an uncleaned temp alias cannot
/// linger alongside a committed destination.
fn finalize_remove_owned_tmp(tmp: &OwnedTmpFile, expected_id: &FileIdentity) -> DbResult<()> {
    match remove_file_if_same_identity(&tmp.path, Some(expected_id)) {
        Ok(true) => Ok(()),
        Ok(false) => Err(DbError::InvalidInput(format!(
            "refusing to commit: temporary file '{}' identity changed before cleanup (preserved; uncleaned_tmp='{}')",
            tmp.path.display(),
            tmp.rel_path
        ))),
        Err(e) => Err(DbError::InvalidInput(format!(
            "refusing to commit: failed to remove temporary file '{}': {e} (uncleaned_tmp='{}')",
            tmp.path.display(),
            tmp.rel_path
        ))),
    }
}

/// Atomically publish `tmp` to `dst_path` WITHOUT EVER overwriting an existing destination.
///
/// - Verifies BEFORE publishing that `tmp.path` still refers to the exact physical file identity
///   created by this operation (`(dev, ino)` on Unix; `(volume_serial_number, file_index)` on
///   Windows). If replaced or unidentifiable, refuses immediately while preserving the foreign file.
/// - Prefers `fs::hard_link` (atomic & O(1) on NTFS/APFS/ext4/ZFS, fails with `AlreadyExists` if
///   `dst_path` exists) and confirms after linking that `dst_path` has the exact owned identity.
/// - Falls back to `OpenOptions::create_new(true)` only when `hard_link` is unsupported, opening
///   and re-verifying the owned `tmp` handle before copying.
/// - Never ignores failure or identity mismatch when removing the temporary name.
pub(crate) fn publish_tmp_exclusively(tmp: &OwnedTmpFile, dst_path: &Path) -> DbResult<PublishOutcome> {
    let Some(expected_id) = tmp.identity.as_ref() else {
        return Err(DbError::InvalidInput(format!(
            "refusing to publish temporary file '{}': missing recorded OS file identity",
            tmp.path.display()
        )));
    };
    let current_tmp_id = FileIdentity::from_regular_non_reparse_path(&tmp.path)?;
    if current_tmp_id.as_ref() != Some(expected_id) {
        return Err(DbError::InvalidInput(format!(
            "refusing to publish temporary file '{}': physical file identity changed before publish (foreign file preserved)",
            tmp.path.display()
        )));
    }

    match fs::hard_link(&tmp.path, dst_path) {
        Ok(()) => {
            let published_dst_id = FileIdentity::from_regular_non_reparse_path(dst_path)?;
            if published_dst_id.as_ref() != Some(expected_id) {
                return Err(DbError::InvalidInput(format!(
                    "refusing to commit: published destination '{}' does not match owned temporary file identity",
                    dst_path.display()
                )));
            }
            finalize_remove_owned_tmp(tmp, expected_id)?;
            Ok(PublishOutcome::Published)
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            finalize_remove_owned_tmp(tmp, expected_id)?;
            Ok(PublishOutcome::AlreadyExists)
        }
        Err(_) => {
            // Fallback for filesystems without hard_link support (e.g., FAT32/exFAT/some SMB):
            // open tmp and verify its handle identity first, then create_new(true) guarantees
            // OS-level refusal if dst_path appeared concurrently.
            let mut tmp_f = File::open(&tmp.path)?;
            if FileIdentity::from_file(&tmp_f).as_ref() != Some(expected_id) {
                return Err(DbError::InvalidInput(format!(
                    "refusing fallback publish of '{}': physical file identity changed before copy (foreign file preserved)",
                    tmp.path.display()
                )));
            }
            let mut dst_f = match OpenOptions::new().write(true).create_new(true).open(dst_path) {
                Ok(f) => f,
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    drop(tmp_f);
                    finalize_remove_owned_tmp(tmp, expected_id)?;
                    return Ok(PublishOutcome::AlreadyExists);
                }
                Err(e) => {
                    return Err(e.into());
                }
            };
            let dst_identity = FileIdentity::from_file(&dst_f);
            let copy_res = (|| -> std::io::Result<()> {
                let mut buf = [0u8; 64 * 1024];
                loop {
                    let n = tmp_f.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    dst_f.write_all(&buf[..n])?;
                }
                dst_f.sync_all()?;
                Ok(())
            })();
            drop(dst_f);
            drop(tmp_f);
            if let Err(e) = copy_res {
                let _ = remove_file_if_same_identity(dst_path, dst_identity.as_ref());
                return Err(e.into());
            }
            finalize_remove_owned_tmp(tmp, expected_id)?;
            Ok(PublishOutcome::Published)
        }
    }
}

impl Database {
    /// Re-verify live host mount & volume identity mid-operation and confirm neither the mounted
    /// `root_path` nor the expected `volume_id` changed since operation start.
    ///
    /// Propagates `dry_run` so dry-run operations (e.g. `verify --dry-run`) NEVER write to
    /// `mount_probe` or any other table.
    pub(crate) fn reverify_expected_mount_live(
        &self,
        expected: &ExpectedMount,
        host_id: &str,
        policy: StoragePolicy,
        identity_req: IdentityRequirement,
        sealed: bool,
        dry_run: bool,
    ) -> DbResult<()> {
        let assess = self.verify_live_for_operation(
            &expected.storage_id,
            host_id,
            policy,
            identity_req,
            sealed,
            dry_run,
        )?;
        if assess.root_path.as_deref() != Some(expected.root_path.as_path()) {
            return Err(DbError::InvalidInput(format!(
                "refusing operation: storage '{}' mount root changed mid-operation on host '{host_id}' (expected '{}', got {:?})",
                expected.storage_id,
                expected.root_path.display(),
                assess.root_path
            )));
        }
        if assess.storage.volume_id.as_deref() != expected.expected_volume_id.as_deref() {
            return Err(DbError::InvalidInput(format!(
                "refusing operation: storage '{}' expected volume_id changed mid-operation (expected {:?}, got {:?})",
                expected.storage_id,
                expected.expected_volume_id,
                assess.storage.volume_id
            )));
        }
        Ok(())
    }

    /// Safely remove an owned temporary file ONLY after re-verifying that the destination mount
    /// still matches `dst_expected`, the path stays contained within the approved root without
    /// symlinks/reparse points, and the file still has the exact `FileIdentity` we created.
    ///
    /// Never deletes an unverified file (e.g., on a swapped volume). Returns `Some(note)` with
    /// the temp relative path whenever cleanup could not remove the file so the caller can record
    /// it in `journal_history.error_message` for later recovery.
    pub(crate) fn safe_cleanup_owned_tmp(
        &self,
        dst_expected: &ExpectedMount,
        host_id: &str,
        policy: StoragePolicy,
        identity_req: IdentityRequirement,
        sealed: bool,
        tmp: &OwnedTmpFile,
    ) -> Option<String> {
        if self
            .reverify_expected_mount_live(dst_expected, host_id, policy, identity_req, sealed, false)
            .is_err()
        {
            return Some(format!(
                "uncleaned_tmp='{}' (mount/volume changed; preserved to avoid deleting unrelated file)",
                tmp.rel_path
            ));
        }
        match ensure_path_contained_in_root(&dst_expected.root_path, &tmp.rel_path, false) {
            Ok(_) => {}
            Err(_) => {
                return Some(format!(
                    "uncleaned_tmp='{}' (path containment unverified; preserved)",
                    tmp.rel_path
                ));
            }
        }
        match remove_file_if_same_identity(&tmp.path, tmp.identity.as_ref()) {
            Ok(true) => None,
            Ok(false) => Some(format!(
                "uncleaned_tmp='{}' (file identity unverified; preserved)",
                tmp.rel_path
            )),
            Err(e) => Some(format!(
                "uncleaned_tmp='{}' (remove failed: {e})",
                tmp.rel_path
            )),
        }
    }
}

#[cfg(test)]
mod tests;
