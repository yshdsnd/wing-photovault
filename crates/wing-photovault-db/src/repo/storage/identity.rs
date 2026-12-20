use std::path::Path;

use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde::Serialize;
use wing_photovault_core::volume::{verify_volume_identity, VolumeCheck};

use super::probe::{bump_storage_probe_epoch, ProbeState};
use super::validate_exact_identifier;
use crate::error::{DbError, DbResult};
use crate::repo::time::now_utc_ns;
use crate::Database;

/// Distinct host-scoped connection & identity classification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IdentityMatchState {
    /// Storage has no `storage_mounts` entry for this host (never falls back to `legacy_location`).
    Unmounted,
    /// No `mount_probe` observation exists for `(storage_key, host_id)`, or `probe_id` is stale.
    Unobserved,
    /// Mount root is inaccessible/offline on this host (NEVER marks files `missing`).
    Offline,
    /// Probe failed due to I/O or OS error (NEVER marks files `missing`).
    Failed,
    /// Mount is online, but `storage_config.volume_id` is not registered yet (distinct from `Verified`).
    Unregistered { detected_id: Option<String> },
    /// Mount is online and `.wing-volume-id` matches `storage_config.volume_id`.
    Verified { volume_id: String },
    /// Mount is online, `storage_config.volume_id` is registered, but `.wing-volume-id` is missing.
    MissingMarker { expected_id: String },
    /// Mount is online, but `.wing-volume-id` does NOT match `storage_config.volume_id`.
    Mismatch {
        expected_id: String,
        detected_id: String,
    },
}

pub(super) fn normalize_volume_id(raw: &str) -> DbResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 128 || trimmed.chars().any(|c| c.is_control()) {
        return Err(DbError::InvalidInput(format!(
            "invalid volume_id '{raw}': must be 1..=128 non-control characters"
        )));
    }
    Ok(trimmed.to_string())
}

pub(super) fn classify_identity(
    expected_volume_id: Option<&str>,
    state: ProbeState,
    detected_id: Option<String>,
) -> IdentityMatchState {
    match state {
        ProbeState::Offline => IdentityMatchState::Offline,
        ProbeState::Failed => IdentityMatchState::Failed,
        ProbeState::Online => match expected_volume_id.map(str::trim).filter(|s| !s.is_empty()) {
            None => IdentityMatchState::Unregistered { detected_id },
            Some(expected) => match detected_id {
                Some(found) if found == expected => IdentityMatchState::Verified {
                    volume_id: found,
                },
                Some(found) => IdentityMatchState::Mismatch {
                    expected_id: expected.to_string(),
                    detected_id: found,
                },
                None => IdentityMatchState::MissingMarker {
                    expected_id: expected.to_string(),
                },
            },
        },
    }
}

impl Database {
    /// Initial registration of `volume_id` for an unregistered (`volume_id IS NULL`) storage.
    ///
    /// Idempotent if the exact same `volume_id` is already registered; refuses if a different
    /// `volume_id` is already registered (use `reregister_storage_volume_id` instead).
    /// Updating `volume_id` fires `invalidate_identity`, requiring a fresh probe before writes.
    pub fn register_storage_volume_id(&self, storage_id: &str, volume_id: &str) -> DbResult<i64> {
        let storage_id = validate_exact_identifier("storage id", storage_id)?;
        let new_vid = normalize_volume_id(volume_id)?;
        let now = now_utc_ns()?;
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let row: Option<(i64, Option<String>)> = tx
            .query_row(
                "SELECT storage_key, volume_id FROM storage_config WHERE id = ?1",
                params![storage_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((key, existing)) = row else {
            return Err(DbError::InvalidInput(format!(
                "unknown storage '{storage_id}'"
            )));
        };
        if let Some(prev) = existing {
            if prev == new_vid {
                tx.commit()?;
                return Ok(key);
            }
            return Err(DbError::InvalidInput(format!(
                "storage '{storage_id}' already has registered volume_id '{prev}'; use reregister_storage_volume_id to replace it"
            )));
        }
        tx.execute(
            "UPDATE storage_config SET volume_id = ?1, updated_at = ?2 WHERE storage_key = ?3",
            params![new_vid, now, key],
        )?;
        bump_storage_probe_epoch(&tx)?;
        tx.commit()?;
        Ok(key)
    }

    /// Explicit re-registration of `volume_id`, requiring `expected_previous` to match
    /// the currently registered `volume_id` (Fail Closed).
    ///
    /// Fires `invalidate_identity`, clearing `mount_probe` across all hosts so every host
    /// must re-probe against the new identity before writing.
    pub fn reregister_storage_volume_id(
        &self,
        storage_id: &str,
        expected_previous: &str,
        new_volume_id: &str,
    ) -> DbResult<i64> {
        let storage_id = validate_exact_identifier("storage id", storage_id)?;
        let expected_prev = normalize_volume_id(expected_previous)?;
        let new_vid = normalize_volume_id(new_volume_id)?;
        let now = now_utc_ns()?;
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let row: Option<(i64, Option<String>)> = tx
            .query_row(
                "SELECT storage_key, volume_id FROM storage_config WHERE id = ?1",
                params![storage_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((key, existing)) = row else {
            return Err(DbError::InvalidInput(format!(
                "unknown storage '{storage_id}'"
            )));
        };
        match existing.as_deref() {
            Some(prev) if prev == expected_prev => {}
            Some(prev) => {
                return Err(DbError::InvalidInput(format!(
                    "volume_id re-registration rejected for storage '{storage_id}': expected previous '{expected_prev}', found '{prev}'"
                )));
            }
            None => {
                return Err(DbError::InvalidInput(format!(
                    "storage '{storage_id}' has no registered volume_id yet; use register_storage_volume_id for initial registration"
                )));
            }
        }
        tx.execute(
            "UPDATE storage_config SET volume_id = ?1, updated_at = ?2 WHERE storage_key = ?3",
            params![new_vid, now, key],
        )?;
        bump_storage_probe_epoch(&tx)?;
        tx.commit()?;
        Ok(key)
    }

    /// Read `<mount.root_path>/.wing-volume-id` on `host_id` and register it for an
    /// unregistered storage without modifying the storage filesystem (safe for `read_only`/`external`).
    ///
    /// Re-verifies `(storage_key, host_id, root_path, volume_id IS NULL)` inside the
    /// registration transaction so a concurrent mount path change aborts registration.
    pub fn register_volume_id_from_mount_marker(
        &self,
        storage_id: &str,
        host_id: &str,
    ) -> DbResult<String> {
        let storage_id = validate_exact_identifier("storage id", storage_id)?;
        let host_id = validate_exact_identifier("host_id", host_id)?;
        let mount = self
            .get_storage_mount(storage_id, host_id)?
            .ok_or_else(|| {
                DbError::InvalidInput(format!(
                    "storage '{storage_id}' has no mount registered for host '{host_id}'"
                ))
            })?;
        if !mount.root_path.is_dir() {
            return Err(DbError::InvalidInput(format!(
                "storage '{storage_id}' on host '{host_id}' is offline ({}); cannot read marker",
                mount.root_path.display()
            )));
        }
        let detected = match verify_volume_identity(&mount.root_path, None) {
            VolumeCheck::Unconstrained { detected: Some(id) } => id,
            _ => {
                return Err(DbError::InvalidInput(format!(
                    "storage '{storage_id}' on host '{host_id}' has no valid .wing-volume-id marker at '{}'",
                    mount.root_path.display()
                )));
            }
        };
        self.commit_volume_id_if_mount_unchanged(
            mount.storage_key,
            storage_id,
            host_id,
            &mount.root_path,
            &detected,
        )?;
        Ok(detected)
    }

    pub(super) fn commit_volume_id_if_mount_unchanged(
        &self,
        storage_key: i64,
        storage_id: &str,
        host_id: &str,
        expected_root: &Path,
        volume_id: &str,
    ) -> DbResult<i64> {
        let new_vid = normalize_volume_id(volume_id)?;
        let now = now_utc_ns()?;
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let current: Option<(Option<String>, String)> = tx
            .query_row(
                "SELECT c.volume_id, m.root_path
                 FROM storage_config c
                 JOIN storage_mounts m
                   ON m.storage_key = c.storage_key AND m.host_id = ?2
                 WHERE c.storage_key = ?1",
                params![storage_key, host_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((existing_vid, cur_root)) = current else {
            return Err(DbError::InvalidInput(format!(
                "mount for storage '{storage_id}' on host '{host_id}' disappeared while reading marker; retry required"
            )));
        };
        if Path::new(&cur_root) != expected_root {
            return Err(DbError::InvalidInput(format!(
                "mount root_path for storage '{storage_id}' on host '{host_id}' changed during marker registration (expected '{}', found '{}'); retry required",
                expected_root.display(),
                cur_root
            )));
        }
        if let Some(prev) = existing_vid {
            if prev == new_vid {
                tx.commit()?;
                return Ok(storage_key);
            }
            return Err(DbError::InvalidInput(format!(
                "storage '{storage_id}' already has registered volume_id '{prev}'; use reregister_storage_volume_id to replace it"
            )));
        }
        tx.execute(
            "UPDATE storage_config SET volume_id = ?1, updated_at = ?2 WHERE storage_key = ?3",
            params![new_vid, now, storage_key],
        )?;
        bump_storage_probe_epoch(&tx)?;
        tx.commit()?;
        Ok(storage_key)
    }
}
