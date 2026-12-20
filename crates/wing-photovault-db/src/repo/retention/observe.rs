use rusqlite::params;

use super::guards::verify_content_matches_history_in_tx;
use super::types::{
    ActiveRetentionRow, RetentionEntityStatus, RetentionObservation, RetentionObservationReport,
};
use crate::error::{DbError, DbResult};
use crate::repo::file_ops::{hash_file_with_algo, ExpectedMount};
use crate::repo::storage::{
    ensure_path_contained_in_root, validate_safe_rel_path, IdentityMatchState, IdentityRequirement,
    StoragePolicy,
};
use crate::Database;

impl Database {
    /// DB-only preflight inspection of an active retention entity (`restore_plan` equivalent).
    ///
    /// Performs ZERO filesystem I/O and ZERO DB mutations. Distinguishes `Unobserved`
    /// (`observation == 'unknown'`) from `MissingOnVerifiedStorage` / `ContentMismatch` so callers
    /// never mistake an unobserved entity for a verified or missing one.
    pub fn check_retained_observation_cached(
        &self,
        event_id: i64,
    ) -> DbResult<RetentionEntityStatus> {
        let active = self.get_active_retention(event_id)?.ok_or_else(|| {
            DbError::InvalidInput(format!(
                "no active retained entity found for event_id #{event_id}"
            ))
        })?;
        verify_content_matches_history_in_tx(
            &self.conn,
            active.content_id,
            active.hash_algo,
            &active.hash_hex,
            active.bytes,
        )?;
        Ok(match active.observation {
            RetentionObservation::Unknown => RetentionEntityStatus::Unobserved,
            RetentionObservation::Missing => RetentionEntityStatus::MissingOnVerifiedStorage,
            RetentionObservation::Corrupted => RetentionEntityStatus::ContentMismatch {
                expected_size: active.bytes,
                actual_size: 0,
                expected_hash: active.hash_hex,
                actual_hash: String::new(),
            },
            RetentionObservation::Present => RetentionEntityStatus::VerifiedPresent {
                byte_size: active.bytes,
                hash_hex: active.hash_hex,
            },
        })
    }

    /// Live-probe and classify the physical entity of an active `retained` row.
    ///
    /// - Strictly distinguishes `Unobserved`, `Offline`, `WrongVolume`, `MissingOnVerifiedStorage`,
    ///   `ContentMismatch`, `UnsafePath`, and `VerifiedPresent`.
    /// - NEVER writes `missing` or `corrupted` when offline, unmounted, or on a wrong volume.
    /// - When `dry_run == true` or `persist_observation == false`, performs ZERO DB writes.
    pub fn observe_retained_entity(
        &self,
        event_id: i64,
        host_id: &str,
        identity_req: IdentityRequirement,
        persist_observation: bool,
        dry_run: bool,
    ) -> DbResult<RetentionObservationReport> {
        let active = self.get_active_retention(event_id)?.ok_or_else(|| {
            DbError::InvalidInput(format!(
                "no active retained entity found for event_id #{event_id}"
            ))
        })?;
        verify_content_matches_history_in_tx(
            &self.conn,
            active.content_id,
            active.hash_algo,
            &active.hash_hex,
            active.bytes,
        )?;

        // When persist_observation == false, also run the live mount probe in dry-run mode
        // so `mount_probe` is NEVER written (true ZERO DB writes).
        let probe_dry_run = dry_run || !persist_observation;
        let (status, new_obs) = self.probe_retained_entity_live(
            &active,
            host_id,
            StoragePolicy::ReadSource,
            identity_req,
            probe_dry_run,
        )?;

        let mut recorded_observation = active.observation;
        if !dry_run && persist_observation {
            if let Some(obs) = new_obs {
                self.conn.execute(
                    "UPDATE retained SET observation = ?1 WHERE event_id = ?2",
                    params![obs.as_str(), event_id],
                )?;
                recorded_observation = obs;
            }
        }

        Ok(RetentionObservationReport {
            event_id: active.event_id,
            kind: active.kind,
            legacy_id: active.legacy_id,
            storage_id: active.storage_id,
            held_path: active.held_path,
            status,
            recorded_observation,
        })
    }

    /// Internal live entity verification returning `(status, persistable_observation)`.
    /// Only returns `Some(obs)` when the verified expected storage is online and identity-matched.
    pub(super) fn probe_retained_entity_live(
        &self,
        active: &ActiveRetentionRow,
        host_id: &str,
        policy: StoragePolicy,
        identity_req: IdentityRequirement,
        dry_run: bool,
    ) -> DbResult<(RetentionEntityStatus, Option<RetentionObservation>)> {
        // First validate DB-sourced held_path syntactically before touching disk.
        if let Err(e) = validate_safe_rel_path(&active.held_path) {
            return Ok((
                RetentionEntityStatus::UnsafePath {
                    detail: e.to_string(),
                },
                None,
            ));
        }

        let assess = match self.probe_mount_live(&active.storage_id, host_id, dry_run) {
            Ok(a) => a,
            Err(e) => {
                return Ok((
                    RetentionEntityStatus::Offline {
                        detail: e.to_string(),
                    },
                    None,
                ));
            }
        };

        match &assess.match_state {
            IdentityMatchState::Unobserved => {
                return Ok((RetentionEntityStatus::Unobserved, None));
            }
            IdentityMatchState::Unmounted
            | IdentityMatchState::Offline
            | IdentityMatchState::Failed => {
                return Ok((
                    RetentionEntityStatus::Offline {
                        detail: format!(
                            "storage '{}' is offline or unmounted on host '{host_id}' ({:?})",
                            active.storage_id, assess.match_state
                        ),
                    },
                    None,
                ));
            }
            IdentityMatchState::Mismatch {
                expected_id,
                detected_id,
            } => {
                return Ok((
                    RetentionEntityStatus::WrongVolume {
                        detail: format!(
                            "storage '{}' volume mismatch: expected '{expected_id}', detected '{detected_id}'",
                            active.storage_id
                        ),
                    },
                    None,
                ));
            }
            IdentityMatchState::MissingMarker { expected_id } => {
                return Ok((
                    RetentionEntityStatus::WrongVolume {
                        detail: format!(
                            "storage '{}' missing volume marker (expected '{expected_id}')",
                            active.storage_id
                        ),
                    },
                    None,
                ));
            }
            IdentityMatchState::Unregistered { .. }
                if identity_req == IdentityRequirement::RequireVerified =>
            {
                return Ok((
                    RetentionEntityStatus::WrongVolume {
                        detail: format!(
                            "storage '{}' has unregistered volume_id while RequireVerified is enforced",
                            active.storage_id
                        ),
                    },
                    None,
                ));
            }
            IdentityMatchState::Verified { .. } | IdentityMatchState::Unregistered { .. } => {}
        }

        // Enforce operation policy (e.g., ManagedWrite rejects read_only/external/retired).
        self.verify_live_for_operation(
            &active.storage_id,
            host_id,
            policy,
            identity_req,
            false,
            dry_run,
        )?;

        let Some(root) = assess.root_path else {
            return Ok((
                RetentionEntityStatus::Offline {
                    detail: format!(
                        "storage '{}' has no mount root on host '{host_id}'",
                        active.storage_id
                    ),
                },
                None,
            ));
        };
        let expected_mount = ExpectedMount {
            storage_id: active.storage_id.clone(),
            root_path: root.clone(),
            expected_volume_id: assess.storage.volume_id.clone(),
        };

        let held_full = match ensure_path_contained_in_root(&root, &active.held_path, false) {
            Ok(p) => p,
            Err(e) => {
                return Ok((
                    RetentionEntityStatus::UnsafePath {
                        detail: e.to_string(),
                    },
                    None,
                ));
            }
        };

        let exists = match held_full.try_exists() {
            Ok(v) => v,
            Err(io_err) => {
                // Re-check mount health so disconnect is classified as Offline, not missing.
                if self
                    .reverify_expected_mount_live(
                        &expected_mount,
                        host_id,
                        StoragePolicy::ReadSource,
                        identity_req,
                        false,
                        dry_run,
                    )
                    .is_err()
                {
                    return Ok((
                        RetentionEntityStatus::Offline {
                            detail: format!("storage disconnected during check: {io_err}"),
                        },
                        None,
                    ));
                }
                return Err(io_err.into());
            }
        };

        if !exists {
            if self
                .reverify_expected_mount_live(
                    &expected_mount,
                    host_id,
                    StoragePolicy::ReadSource,
                    identity_req,
                    false,
                    dry_run,
                )
                .is_err()
            {
                return Ok((
                    RetentionEntityStatus::Offline {
                        detail: "storage mount or volume changed during existence check".into(),
                    },
                    None,
                ));
            }
            return Ok((
                RetentionEntityStatus::MissingOnVerifiedStorage,
                Some(RetentionObservation::Missing),
            ));
        }

        let (actual_size, actual_hash) = match hash_file_with_algo(&held_full, active.hash_algo) {
            Ok(v) => v,
            Err(e) => {
                if self
                    .reverify_expected_mount_live(
                        &expected_mount,
                        host_id,
                        StoragePolicy::ReadSource,
                        identity_req,
                        false,
                        dry_run,
                    )
                    .is_err()
                {
                    return Ok((
                        RetentionEntityStatus::Offline {
                            detail: format!("storage disconnected during hash read: {e}"),
                        },
                        None,
                    ));
                }
                return Err(e);
            }
        };

        if actual_size != active.bytes || actual_hash != active.hash_hex {
            if self
                .reverify_expected_mount_live(
                    &expected_mount,
                    host_id,
                    StoragePolicy::ReadSource,
                    identity_req,
                    false,
                    dry_run,
                )
                .is_err()
            {
                return Ok((
                    RetentionEntityStatus::WrongVolume {
                        detail: "storage mount or volume changed during content hash verification"
                            .into(),
                    },
                    None,
                ));
            }
            return Ok((
                RetentionEntityStatus::ContentMismatch {
                    expected_size: active.bytes,
                    actual_size,
                    expected_hash: active.hash_hex.clone(),
                    actual_hash,
                },
                Some(RetentionObservation::Corrupted),
            ));
        }

        Ok((
            RetentionEntityStatus::VerifiedPresent {
                byte_size: actual_size,
                hash_hex: actual_hash,
            },
            Some(RetentionObservation::Present),
        ))
    }
}
