use std::path::{Path, PathBuf};

use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde::Serialize;
use uuid::Uuid;
use wing_photovault_core::volume::read_volume_id_marker;

use super::config::StorageConfigRow;
use super::identity::{classify_identity, IdentityMatchState};
use super::validate_exact_identifier;
use crate::error::{DbError, DbResult};
use crate::repo::time::now_utc_ns;
use crate::Database;

/// Persisted `mount_probe.state` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeState {
    Online,
    Offline,
    Failed,
}

impl ProbeState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Online => "online",
            Self::Offline => "offline",
            Self::Failed => "failed",
        }
    }

    pub fn parse(raw: &str) -> DbResult<Self> {
        match raw {
            "online" => Ok(Self::Online),
            "offline" => Ok(Self::Offline),
            "failed" => Ok(Self::Failed),
            other => Err(DbError::InvalidInput(format!(
                "invalid mount_probe state '{other}'"
            ))),
        }
    }
}

/// Snapshot captured at the start of a probe so concurrent config/mount changes,
/// ABA invalidation round-trips, or intervening probe commits can be detected
/// (clock-independent CAS) before recording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeContext {
    pub storage_key: i64,
    pub storage_id: String,
    pub host_id: String,
    pub probe_id: String,
    /// The `mount_probe.probe_id` observed when this probe began (`None` if unobserved).
    pub prior_probe_id: Option<String>,
    /// Monotonic `storage_probe_epoch` observed in `catalog_meta` when this probe began.
    /// Prevents ABA races where `mount_probe` is created and then deleted via retire/path
    /// round-trips before a delayed probe commits.
    pub prior_probe_epoch: i64,
    pub root_path: PathBuf,
    pub expected_volume_id: Option<String>,
    pub retired: bool,
}

/// Pure filesystem probe observation (zero DB writes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeObservation {
    pub probe_id: String,
    pub state: ProbeState,
    pub detected_id: Option<String>,
    pub checked_at: i64,
}

/// Result of attempting to commit a probe observation to `mount_probe`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeRecordOutcome {
    Recorded,
    /// Config (`volume_id`, `retired`) or mount (`root_path`) changed while probing;
    /// the stale observation was discarded without mutating `mount_probe`.
    DiscardedStale,
}

/// Combined host-scoped mount assessment for authorization and reporting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MountAssessment {
    pub storage: StorageConfigRow,
    pub host_id: String,
    pub root_path: Option<PathBuf>,
    pub probe_id: Option<String>,
    pub checked_at: Option<i64>,
    pub match_state: IdentityMatchState,
}

const STORAGE_PROBE_EPOCH_KEY: &str = "storage_probe_epoch";

fn read_storage_probe_epoch(conn: &rusqlite::Connection) -> DbResult<i64> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM catalog_meta WHERE key = ?1",
            params![STORAGE_PROBE_EPOCH_KEY],
            |r| r.get(0),
        )
        .optional()?;
    match raw {
        None => Ok(0),
        Some(s) => s.parse::<i64>().map_err(|_| {
            DbError::UnsupportedSchema(format!(
                "invalid catalog_meta {STORAGE_PROBE_EPOCH_KEY} value '{s}'"
            ))
        }),
    }
}

pub(super) fn bump_storage_probe_epoch(tx: &rusqlite::Transaction<'_>) -> DbResult<i64> {
    let cur = read_storage_probe_epoch(tx)?;
    let next = cur
        .checked_add(1)
        .ok_or_else(|| DbError::InvalidInput("storage_probe_epoch overflow".into()))?;
    tx.execute(
        "INSERT INTO catalog_meta (key, value, updated_at)
         VALUES (?1, ?2, datetime('now'))
         ON CONFLICT(key) DO UPDATE SET
           value = excluded.value,
           updated_at = excluded.updated_at",
        params![STORAGE_PROBE_EPOCH_KEY, next.to_string()],
    )?;
    Ok(next)
}

/// Pure filesystem probe for `ctx` (no DB writes; safe for `--dry-run`).
pub fn execute_fs_probe(ctx: &ProbeContext) -> DbResult<ProbeObservation> {
    let checked_at = now_utc_ns()?;
    if !ctx.root_path.is_dir() {
        return Ok(ProbeObservation {
            probe_id: ctx.probe_id.clone(),
            state: ProbeState::Offline,
            detected_id: None,
            checked_at,
        });
    }
    let detected_id = read_volume_id_marker(&ctx.root_path);
    Ok(ProbeObservation {
        probe_id: ctx.probe_id.clone(),
        state: ProbeState::Online,
        detected_id,
        checked_at,
    })
}

impl Database {
    /// Begin a host-scoped probe by snapshotting `(root_path, volume_id, retired, prior_probe_id)`
    /// and minting a fresh `probe_id`. Works on read-only connections (zero DB writes).
    pub fn begin_mount_probe(&self, storage_id: &str, host_id: &str) -> DbResult<ProbeContext> {
        let storage_id = validate_exact_identifier("storage id", storage_id)?;
        let host_id = validate_exact_identifier("host_id", host_id)?;
        let storage = self
            .get_storage_config(storage_id)?
            .ok_or_else(|| DbError::InvalidInput(format!("unknown storage '{storage_id}'")))?;
        let mount = self
            .get_storage_mount(storage_id, host_id)?
            .ok_or_else(|| {
                DbError::InvalidInput(format!(
                    "storage '{storage_id}' has no mount registered for host '{host_id}'"
                ))
            })?;
        let prior_probe_id: Option<String> = self
            .conn
            .query_row(
                "SELECT probe_id FROM mount_probe WHERE storage_key = ?1 AND host_id = ?2",
                params![storage.storage_key, host_id],
                |r| r.get(0),
            )
            .optional()?;
        let prior_probe_epoch = read_storage_probe_epoch(&self.conn)?;
        Ok(ProbeContext {
            storage_key: storage.storage_key,
            storage_id: storage.id,
            host_id: mount.host_id,
            probe_id: Uuid::now_v7().to_string(),
            prior_probe_id,
            prior_probe_epoch,
            root_path: mount.root_path,
            expected_volume_id: storage.volume_id,
            retired: storage.retired,
        })
    }

    /// Record a probe observation into `mount_probe` inside an `IMMEDIATE` transaction.
    ///
    /// Re-verifies `(root_path, volume_id, retired)` AND performs a clock-independent CAS
    /// on both `storage_probe_epoch == ctx.prior_probe_epoch` (preventing ABA races across
    /// retire/path/identity round-trips) and `mount_probe.probe_id == ctx.prior_probe_id`.
    /// If anything changed after `begin_mount_probe`, discards as `DiscardedStale` without
    /// mutating `mount_probe`.
    pub fn record_mount_probe(
        &self,
        ctx: &ProbeContext,
        obs: &ProbeObservation,
    ) -> DbResult<ProbeRecordOutcome> {
        if obs.probe_id != ctx.probe_id {
            return Err(DbError::InvalidInput(format!(
                "probe_id mismatch: context '{}' vs observation '{}'",
                ctx.probe_id, obs.probe_id
            )));
        }
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let current: Option<(Option<String>, i64, String)> = tx
            .query_row(
                "SELECT c.volume_id, c.retired, m.root_path
                 FROM storage_config c
                 JOIN storage_mounts m
                   ON m.storage_key = c.storage_key AND m.host_id = ?2
                 WHERE c.storage_key = ?1",
                params![ctx.storage_key, ctx.host_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;

        let Some((cur_vid, cur_retired, cur_root)) = current else {
            tx.commit()?;
            return Ok(ProbeRecordOutcome::DiscardedStale);
        };
        if cur_vid != ctx.expected_volume_id
            || (cur_retired != 0) != ctx.retired
            || Path::new(&cur_root) != ctx.root_path.as_path()
        {
            tx.commit()?;
            return Ok(ProbeRecordOutcome::DiscardedStale);
        }

        let cur_epoch = read_storage_probe_epoch(&tx)?;
        if cur_epoch != ctx.prior_probe_epoch {
            tx.commit()?;
            return Ok(ProbeRecordOutcome::DiscardedStale);
        }

        // Clock-independent CAS: refuse to overwrite if another probe was recorded (or
        // cleared) since `begin_mount_probe` captured `ctx.prior_probe_id`.
        let existing_probe_id: Option<String> = tx
            .query_row(
                "SELECT probe_id FROM mount_probe WHERE storage_key = ?1 AND host_id = ?2",
                params![ctx.storage_key, ctx.host_id],
                |r| r.get(0),
            )
            .optional()?;
        if existing_probe_id != ctx.prior_probe_id {
            tx.commit()?;
            return Ok(ProbeRecordOutcome::DiscardedStale);
        }

        tx.execute(
            "INSERT INTO mount_probe (storage_key, host_id, probe_id, checked_at, state, detected_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(storage_key, host_id) DO UPDATE SET
               probe_id = excluded.probe_id,
               checked_at = excluded.checked_at,
               state = excluded.state,
               detected_id = excluded.detected_id",
            params![
                ctx.storage_key,
                ctx.host_id,
                obs.probe_id,
                obs.checked_at,
                obs.state.as_str(),
                obs.detected_id,
            ],
        )?;
        tx.commit()?;
        Ok(ProbeRecordOutcome::Recorded)
    }

    /// Inspect the stored host-scoped observation from `mount_probe` (works on read-only DBs).
    ///
    /// If `require_probe_id` is `Some(id)` and the stored `probe_id` differs, reports
    /// `IdentityMatchState::Unobserved` so stale results are never reused.
    pub fn inspect_mount_assessment(
        &self,
        storage_id: &str,
        host_id: &str,
        require_probe_id: Option<&str>,
    ) -> DbResult<MountAssessment> {
        let storage = self
            .get_storage_config(storage_id)?
            .ok_or_else(|| DbError::InvalidInput(format!("unknown storage '{storage_id}'")))?;
        let Some(mount) = self.get_storage_mount(storage_id, host_id)? else {
            return Ok(MountAssessment {
                storage,
                host_id: host_id.to_string(),
                root_path: None,
                probe_id: None,
                checked_at: None,
                match_state: IdentityMatchState::Unmounted,
            });
        };

        let probe_row: Option<(String, i64, String, Option<String>)> = self
            .conn
            .query_row(
                "SELECT probe_id, checked_at, state, detected_id
                 FROM mount_probe
                 WHERE storage_key = ?1 AND host_id = ?2",
                params![storage.storage_key, host_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;

        let Some((probe_id, checked_at, state_str, detected_id)) = probe_row else {
            return Ok(MountAssessment {
                storage,
                host_id: host_id.to_string(),
                root_path: Some(mount.root_path),
                probe_id: None,
                checked_at: None,
                match_state: IdentityMatchState::Unobserved,
            });
        };

        if let Some(expected_pid) = require_probe_id {
            if probe_id != expected_pid {
                return Ok(MountAssessment {
                    storage,
                    host_id: host_id.to_string(),
                    root_path: Some(mount.root_path),
                    probe_id: Some(probe_id),
                    checked_at: Some(checked_at),
                    match_state: IdentityMatchState::Unobserved,
                });
            }
        }

        let state = ProbeState::parse(&state_str)?;
        let match_state = classify_identity(storage.volume_id.as_deref(), state, detected_id);
        Ok(MountAssessment {
            storage,
            host_id: host_id.to_string(),
            root_path: Some(mount.root_path),
            probe_id: Some(probe_id),
            checked_at: Some(checked_at),
            match_state,
        })
    }

    /// Run a live host-scoped probe. When `dry_run` is `true`, performs ZERO DB writes
    /// (safe on read-only connections); when `false`, records the result race-safely.
    pub fn probe_mount_live(
        &self,
        storage_id: &str,
        host_id: &str,
        dry_run: bool,
    ) -> DbResult<MountAssessment> {
        let storage = self
            .get_storage_config(storage_id)?
            .ok_or_else(|| DbError::InvalidInput(format!("unknown storage '{storage_id}'")))?;
        if self.get_storage_mount(storage_id, host_id)?.is_none() {
            return Ok(MountAssessment {
                storage,
                host_id: host_id.to_string(),
                root_path: None,
                probe_id: None,
                checked_at: None,
                match_state: IdentityMatchState::Unmounted,
            });
        }
        let ctx = self.begin_mount_probe(storage_id, host_id)?;
        let obs = execute_fs_probe(&ctx)?;
        if !dry_run {
            let outcome = self.record_mount_probe(&ctx, &obs)?;
            if outcome == ProbeRecordOutcome::DiscardedStale {
                return Err(DbError::InvalidInput(format!(
                    "storage '{storage_id}' config or mount changed concurrently during live probe; retry required"
                )));
            }
            return self.inspect_mount_assessment(storage_id, host_id, Some(&ctx.probe_id));
        }
        let match_state = classify_identity(
            storage.volume_id.as_deref(),
            obs.state,
            obs.detected_id,
        );
        Ok(MountAssessment {
            storage,
            host_id: host_id.to_string(),
            root_path: Some(ctx.root_path),
            probe_id: Some(obs.probe_id),
            checked_at: Some(obs.checked_at),
            match_state,
        })
    }
}
