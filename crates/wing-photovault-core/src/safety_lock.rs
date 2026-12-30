//! Cross-process Safety Lock (OS file locks) for WING PhotoVault.
//!
//! Design contract: `docs/development/adr/0013-phase6-job-architecture.md` §4.1.
//!
//! - Uses `std::fs::File::try_lock` / `try_lock_shared` (no `unsafe`, OS-released on crash).
//! - Lock files live in a local directory adjacent to the catalog DB (`<dir>/.<db_name>.locks/`),
//!   never inside photo/backup storages (respecting `read_only` / `external` invariants).
//! - Lock files are strictly 0-byte OS lock sentinels (never written to, so Windows mandatory
//!   locks never interfere with readers; never `remove_file`'d on release to avoid inode races).
//! - Acquired strictly in canonical order (`Catalog` -> `Storage(id asc)` -> `Attempt(id)`)
//!   with non-blocking Fail-Closed rollback if any lock is busy.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, CoreResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LockMode {
    Shared,
    Exclusive,
}

impl LockMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::Exclusive => "exclusive",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LockResource {
    Catalog,
    Storage(String),
    Attempt(String),
    Daemon,
}

impl LockResource {
    pub fn display_name(&self) -> String {
        match self {
            Self::Catalog => "catalog".to_string(),
            Self::Storage(id) => format!("storage:{id}"),
            Self::Attempt(id) => format!("attempt:{id}"),
            Self::Daemon => "daemon".to_string(),
        }
    }

    /// Deterministic, path-traversal-proof, case-collision-proof lock filename.
    pub fn lock_file_name(&self) -> String {
        match self {
            Self::Catalog => "catalog.lock".to_string(),
            Self::Storage(id) => format!("storage-{}.lock", safe_lock_stem(id)),
            Self::Attempt(id) => format!("attempt-{}.lock", safe_lock_stem(id)),
            Self::Daemon => "daemon.lock".to_string(),
        }
    }
}

/// Produce a filesystem-safe, case-collision-free stem: `<sanitized_prefix>-<blake3_16hex>`.
fn safe_lock_stem(raw: &str) -> String {
    let mut prefix = String::with_capacity(24);
    for ch in raw.chars() {
        if prefix.len() >= 24 {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            prefix.push(ch.to_ascii_lowercase());
        } else {
            prefix.push('_');
        }
    }
    let prefix = prefix.trim_matches('_');
    let hash = blake3::hash(raw.as_bytes()).to_hex();
    let short_hash = &hash[..16];
    if prefix.is_empty() {
        short_hash.to_string()
    } else {
        format!("{prefix}-{short_hash}")
    }
}

/// Canonical set of Safety Locks requested by an operation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LockRequest {
    catalog: Option<LockMode>,
    storages: BTreeMap<String, LockMode>,
    attempt: Option<String>,
    daemon: bool,
}

impl LockRequest {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_catalog(mut self, mode: LockMode) -> Self {
        self.add_catalog(mode);
        self
    }

    pub fn add_catalog(&mut self, mode: LockMode) {
        self.catalog = Some(match self.catalog {
            Some(existing) => existing.max(mode),
            None => mode,
        });
    }

    pub fn with_storage(mut self, storage_id: impl Into<String>, mode: LockMode) -> Self {
        self.add_storage(storage_id, mode);
        self
    }

    /// Add a storage lock. Duplicate storage IDs are upgraded to `Exclusive` if either asks for it.
    pub fn add_storage(&mut self, storage_id: impl Into<String>, mode: LockMode) {
        let id = storage_id.into();
        if id.trim().is_empty() {
            return;
        }
        self.storages
            .entry(id)
            .and_modify(|existing| *existing = (*existing).max(mode))
            .or_insert(mode);
    }

    pub fn with_attempt(mut self, attempt_id: impl Into<String>) -> Self {
        self.set_attempt(attempt_id);
        self
    }

    pub fn set_attempt(&mut self, attempt_id: impl Into<String>) {
        let id = attempt_id.into();
        if !id.trim().is_empty() {
            self.attempt = Some(id);
        }
    }

    pub fn with_daemon(mut self) -> Self {
        self.set_daemon();
        self
    }

    pub fn set_daemon(&mut self) {
        self.daemon = true;
    }

    pub fn is_empty(&self) -> bool {
        self.catalog.is_none() && self.storages.is_empty() && self.attempt.is_none() && !self.daemon
    }

    /// Returns lock entries in canonical acquisition order:
    /// `Catalog` -> `Storage(id asc)` -> `Attempt(id)` -> `Daemon`.
    pub fn canonical_entries(&self) -> Vec<(LockResource, LockMode)> {
        let mut out = Vec::with_capacity(
            usize::from(self.catalog.is_some())
                + self.storages.len()
                + usize::from(self.attempt.is_some())
                + usize::from(self.daemon),
        );
        if let Some(mode) = self.catalog {
            out.push((LockResource::Catalog, mode));
        }
        for (id, &mode) in &self.storages {
            out.push((LockResource::Storage(id.clone()), mode));
        }
        if let Some(attempt_id) = &self.attempt {
            out.push((LockResource::Attempt(attempt_id.clone()), LockMode::Exclusive));
        }
        if self.daemon {
            out.push((LockResource::Daemon, LockMode::Exclusive));
        }
        out
    }
}

/// Directory holding OS lock sentinel files for a specific catalog DB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafetyLockDir {
    dir: PathBuf,
}

impl SafetyLockDir {
    /// Compute the lock directory adjacent to `catalog_db_path`:
    /// `<canonical_parent>/.<canonical_db_file_name>.locks`.
    ///
    /// When `catalog_db_path` already exists (including as a symlink to the real DB file),
    /// resolves the target file itself via `fs::canonicalize` so both the real path and any
    /// symlink alias share the exact same `.locks` directory.
    pub fn for_catalog_db(catalog_db_path: &Path) -> CoreResult<Self> {
        let resolved_db_path = match fs::symlink_metadata(catalog_db_path) {
            Ok(_) => fs::canonicalize(catalog_db_path).map_err(|source| CoreError::Io {
                path: catalog_db_path.to_path_buf(),
                source,
            })?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let file_name = catalog_db_path
                    .file_name()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        CoreError::ConfigInvalid(format!(
                            "catalog db path must include a valid file name: {}",
                            catalog_db_path.display()
                        ))
                    })?;
                let parent = catalog_db_path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
                let normalized_parent =
                    fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
                normalized_parent.join(file_name)
            }
            Err(source) => {
                return Err(CoreError::Io {
                    path: catalog_db_path.to_path_buf(),
                    source,
                });
            }
        };

        let file_name = resolved_db_path
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                CoreError::ConfigInvalid(format!(
                    "catalog db path must include a valid UTF-8 file name: {}",
                    resolved_db_path.display()
                ))
            })?;
        let parent = resolved_db_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let lock_dir = parent.join(format!(".{file_name}.locks"));
        Ok(Self { dir: lock_dir })
    }

    pub fn from_dir(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn path(&self) -> &Path {
        &self.dir
    }

    pub fn lock_file_path(&self, resource: &LockResource) -> PathBuf {
        self.dir.join(resource.lock_file_name())
    }

    /// Acquire all requested locks non-blockingly in canonical order.
    ///
    /// - Empty requests return an empty guard without creating any directory or file (dry-run safe).
    /// - If any lock is busy, all already-acquired locks are immediately released and `CoreError::LockBusy` is returned.
    pub fn try_acquire(&self, request: &LockRequest) -> CoreResult<SafetyLockGuard> {
        let entries = request.canonical_entries();
        if entries.is_empty() {
            return Ok(SafetyLockGuard { held: Vec::new() });
        }

        fs::create_dir_all(&self.dir).map_err(|source| CoreError::Io {
            path: self.dir.clone(),
            source,
        })?;

        let mut held = Vec::with_capacity(entries.len());
        for (resource, mode) in entries {
            let lock_path = self.lock_file_path(&resource);
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&lock_path)
                .map_err(|source| CoreError::Io {
                    path: lock_path.clone(),
                    source,
                })?;

            let lock_res = match mode {
                LockMode::Exclusive => file.try_lock(),
                LockMode::Shared => file.try_lock_shared(),
            };

            match lock_res {
                Ok(()) => {
                    held.push(HeldLock {
                        resource,
                        mode,
                        path: lock_path,
                        file,
                    });
                }
                Err(TryLockError::WouldBlock) => {
                    // Explicitly release everything already acquired before returning.
                    drop(SafetyLockGuard { held });
                    return Err(CoreError::LockBusy {
                        resource: resource.display_name(),
                        mode: mode.as_str().to_string(),
                        lock_path,
                    });
                }
                Err(TryLockError::Error(source)) => {
                    drop(SafetyLockGuard { held });
                    return Err(CoreError::Io {
                        path: lock_path,
                        source,
                    });
                }
            }
        }

        Ok(SafetyLockGuard { held })
    }

    /// Probe whether a worker attempt lock is currently held by a live process.
    ///
    /// Never creates a lock file when absent (read-only probe).
    pub fn is_attempt_alive(&self, attempt_id: &str) -> CoreResult<bool> {
        self.is_exclusive_lock_held(&LockResource::Attempt(attempt_id.to_string()))
    }

    /// Probe whether the resident job daemon lock is currently held by a live process.
    ///
    /// Never creates a lock file when absent (read-only probe).
    pub fn is_daemon_alive(&self) -> CoreResult<bool> {
        self.is_exclusive_lock_held(&LockResource::Daemon)
    }

    fn is_exclusive_lock_held(&self, resource: &LockResource) -> CoreResult<bool> {
        let lock_path = self.lock_file_path(resource);
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .create(false)
            .open(&lock_path)
        {
            Ok(f) => f,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(source) => {
                return Err(CoreError::Io {
                    path: lock_path,
                    source,
                });
            }
        };

        match file.try_lock() {
            Ok(()) => {
                let _ = file.unlock();
                Ok(false)
            }
            Err(TryLockError::WouldBlock) => Ok(true),
            Err(TryLockError::Error(source)) => Err(CoreError::Io {
                path: lock_path,
                source,
            }),
        }
    }
}

#[derive(Debug)]
struct HeldLock {
    resource: LockResource,
    mode: LockMode,
    path: PathBuf,
    file: File,
}

/// RAII guard holding one or more OS file locks.
///
/// Releasing the guard unlocks and closes file handles without deleting `.lock` files.
#[derive(Debug)]
pub struct SafetyLockGuard {
    held: Vec<HeldLock>,
}

impl SafetyLockGuard {
    pub fn is_empty(&self) -> bool {
        self.held.is_empty()
    }

    pub fn held_resources(&self) -> Vec<(&LockResource, LockMode, &Path)> {
        self.held
            .iter()
            .map(|h| (&h.resource, h.mode, h.path.as_path()))
            .collect()
    }
}

impl Drop for SafetyLockGuard {
    fn drop(&mut self) {
        // Release in reverse acquisition order; ignore unlock errors on drop (close releases anyway).
        for h in self.held.iter().rev() {
            let _ = h.file.unlock();
        }
    }
}

#[cfg(test)]
mod tests;
