//! D3a: Catalog internal integer `storage_key`, host-scoped mount observation
//! (`mount_probe`), volume identity registration/re-registration, and Fail-Closed
//! operation-scoped authorization.
//!
//! Design contract: `docs/development/schema-v11.md` §D3a・D8 and `docs/development/benchmarks/b8-storage.md`.

use std::path::{Path, PathBuf};

use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde::Serialize;
use uuid::Uuid;
use wing_photovault_core::config::StorageConfig;
use wing_photovault_core::model::StorageStatus;
use wing_photovault_core::volume::{read_volume_id_marker, verify_volume_identity, VolumeCheck};

use crate::error::{DbError, DbResult};
use crate::repo::assets::bump_catalog_generation;
use crate::repo::time::now_utc_ns;
use crate::Database;

/// Row from `storage_config`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StorageConfigRow {
    pub storage_key: i64,
    pub id: String,
    pub media_type: String,
    pub tier: String,
    pub volume_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub access_mode: String,
    pub backup_mode: String,
    pub failure_domain: Option<String>,
    pub priority: i64,
    pub backup_domain: Option<String>,
    pub retired: bool,
}

/// Row from `storage_mounts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StorageMountRow {
    pub storage_key: i64,
    pub storage_id: String,
    pub host_id: String,
    pub root_path: PathBuf,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Read-only historical row from `legacy_location`.
/// Never used as a mount path fallback or current host observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LegacyLocationRow {
    pub storage_key: i64,
    pub root_path: String,
    pub status: String,
    pub last_seen_at: Option<i64>,
}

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

/// Operation-scoped storage access policy (Fail Closed), mirroring CLI C2 `StoragePolicy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoragePolicy {
    /// Read-only source (restore source, verify source, backup read).
    /// Permits `read_only`, `external`, `backup`, `sealed`, and `retired` while still
    /// requiring online + valid identity + current `probe_id`.
    ReadSource,
    /// Writable non-backup managed storage (`import`, `trash --put`, restore destination).
    /// Explicit tier allowlist: `inbox`, `hot`, `warm`, `archive`, `quarantine`.
    ManagedWrite,
    /// Writable managed storage including Quarantine and Managed Backup boxes.
    /// Explicit tier allowlist: `inbox`, `hot`, `warm`, `archive`, `backup`, `quarantine`.
    MutableStorage,
    /// Writable Hot/Warm/Archive storage for tier moves (`inbox`, `backup`, `quarantine` excluded).
    TierMove,
    /// Writable Archive storage for archive eviction (`tier == 'archive'` only).
    ArchiveEvict,
    /// Writable non-backup managed storage (`backup_mode == 'none'`) for conflict resolution.
    /// Explicit tier allowlist: `inbox`, `hot`, `warm`, `archive`, `quarantine`.
    ConflictTarget,
    /// Writable, non-sealed Managed Backup destination (`tier == 'backup'`, `backup_mode == 'managed'`).
    BackupWrite,
}

/// Staged identity enforcement policy for migrating unregistered storages to verified identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentityRequirement {
    /// Transitional staged mode: allows `Verified` and `Unregistered` (when `volume_id IS NULL`),
    /// while still strictly rejecting `Unmounted`, `Unobserved`, `Offline`, `Failed`,
    /// `MissingMarker`, and `Mismatch`.
    AllowUnregistered,
    /// Strict final mode: allows ONLY `Verified`. Rejects `Unregistered` and guides registration.
    RequireVerified,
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

fn bump_storage_probe_epoch(tx: &rusqlite::Transaction<'_>) -> DbResult<i64> {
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

// Keep the caller's connection (including any uncommitted transaction).
// Callers that expect SQLite's QueryReturnedNoRows use this directly.
pub(super) fn lookup_storage_key(
    conn: &rusqlite::Connection,
    storage_id: &str,
) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT storage_key FROM storage_config WHERE id = ?1",
        params![storage_id],
        |r| r.get(0),
    )
}

pub(super) fn require_storage_key(conn: &rusqlite::Connection, storage_id: &str) -> DbResult<i64> {
    lookup_storage_key(conn, storage_id)
        .optional()?
        .ok_or_else(|| DbError::InvalidInput(format!("unknown storage '{storage_id}'")))
}

/// Validate a canonical identifier (`storage_id`, `host_id`) WITHOUT silently trimming.
/// Rejects empty strings, leading/trailing whitespace, and control characters so
/// `" disk "` can never alias or overwrite `"disk"`.
fn validate_exact_identifier<'a>(label: &str, raw: &'a str) -> DbResult<&'a str> {
    if raw.is_empty() {
        return Err(DbError::InvalidInput(format!("{label} must not be empty")));
    }
    if raw.trim() != raw {
        return Err(DbError::InvalidInput(format!(
            "{label} '{raw}' must not have leading or trailing whitespace"
        )));
    }
    if raw.chars().any(|c| c.is_control()) {
        return Err(DbError::InvalidInput(format!(
            "{label} '{raw}' must not contain control characters"
        )));
    }
    Ok(raw)
}

fn normalize_non_empty(label: &str, raw: &str) -> DbResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(DbError::InvalidInput(format!("{label} must not be empty")));
    }
    Ok(trimmed.to_string())
}

fn normalize_volume_id(raw: &str) -> DbResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 128 || trimmed.chars().any(|c| c.is_control()) {
        return Err(DbError::InvalidInput(format!(
            "invalid volume_id '{raw}': must be 1..=128 non-control characters"
        )));
    }
    Ok(trimmed.to_string())
}

fn classify_identity(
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

/// Pure Fail-Closed authorization check against a freshly assessed mount.
///
/// Enforces:
/// 1. Exact `probe_id` match (rejects unobserved or stale observations from earlier operations).
/// 2. Operation-scoped policy (`read_only`, `external`, `retired`, `tier`, `backup_mode`, `sealed`).
/// 3. Connection & volume identity state against `identity_req`.
pub fn authorize_storage_operation(
    assessment: &MountAssessment,
    expected_probe_id: &str,
    policy: StoragePolicy,
    identity_req: IdentityRequirement,
    sealed: bool,
) -> DbResult<()> {
    let st = &assessment.storage;

    // 1. Operation-scoped policy check (Fail Closed on read_only / external / retired / sealed
    //    and ANY unknown tier, access_mode, or backup_mode).
    let is_managed_access = st.access_mode == "managed";
    let is_known_writable_backup_mode = matches!(st.backup_mode.as_str(), "none" | "managed");
    let allows_mutation = is_managed_access && is_known_writable_backup_mode && !st.retired;

    match policy {
        StoragePolicy::ReadSource => {}
        StoragePolicy::ManagedWrite => {
            let allowed_tier = matches!(
                st.tier.as_str(),
                "inbox" | "hot" | "warm" | "archive" | "quarantine"
            );
            if !allows_mutation || !allowed_tier {
                return Err(DbError::InvalidInput(format!(
                    "refusing managed write on storage '{}' (tier={}, access_mode={}, backup_mode={}, retired={}; Fail Closed)",
                    st.id, st.tier, st.access_mode, st.backup_mode, st.retired
                )));
            }
        }
        StoragePolicy::MutableStorage => {
            let allowed_tier = matches!(
                st.tier.as_str(),
                "inbox" | "hot" | "warm" | "archive" | "backup" | "quarantine"
            );
            if !allows_mutation || !allowed_tier {
                return Err(DbError::InvalidInput(format!(
                    "refusing mutation on protected/retired/unknown storage '{}' (tier={}, access_mode={}, backup_mode={}, retired={}; Fail Closed)",
                    st.id, st.tier, st.access_mode, st.backup_mode, st.retired
                )));
            }
        }
        StoragePolicy::TierMove => {
            let allowed_tier = matches!(st.tier.as_str(), "hot" | "warm" | "archive");
            if !allows_mutation || !allowed_tier {
                return Err(DbError::InvalidInput(format!(
                    "refusing tier move on storage '{}' (tier={}, access_mode={}, backup_mode={}, retired={}; Fail Closed)",
                    st.id, st.tier, st.access_mode, st.backup_mode, st.retired
                )));
            }
        }
        StoragePolicy::ArchiveEvict => {
            if st.tier != "archive" || !allows_mutation {
                return Err(DbError::InvalidInput(format!(
                    "refusing archive eviction on storage '{}' (tier={}, access_mode={}, backup_mode={}, retired={}; Fail Closed)",
                    st.id, st.tier, st.access_mode, st.backup_mode, st.retired
                )));
            }
        }
        StoragePolicy::ConflictTarget => {
            let allowed_tier = matches!(
                st.tier.as_str(),
                "inbox" | "hot" | "warm" | "archive" | "quarantine"
            );
            if !allows_mutation || !allowed_tier || st.backup_mode != "none" {
                return Err(DbError::InvalidInput(format!(
                    "refusing conflict resolution write on storage '{}' (tier={}, access_mode={}, backup_mode={}, retired={}; Fail Closed)",
                    st.id, st.tier, st.access_mode, st.backup_mode, st.retired
                )));
            }
        }
        StoragePolicy::BackupWrite => {
            if sealed {
                return Err(DbError::InvalidInput(format!(
                    "refusing backup write to sealed storage '{}' (Fail Closed)",
                    st.id
                )));
            }
            if !allows_mutation || st.tier != "backup" || st.backup_mode != "managed" {
                return Err(DbError::InvalidInput(format!(
                    "refusing backup write to storage '{}' (tier={}, access_mode={}, backup_mode={}, retired={}; Fail Closed)",
                    st.id, st.tier, st.access_mode, st.backup_mode, st.retired
                )));
            }
        }
    }

    // 2. Reject stale or missing probe_id before trusting observation state.
    if assessment.probe_id.as_deref() != Some(expected_probe_id) {
        return Err(DbError::InvalidInput(format!(
            "storage '{}' on host '{}' has no matching live probe (expected probe_id '{}', got {:?}; Fail Closed)",
            st.id, assessment.host_id, expected_probe_id, assessment.probe_id
        )));
    }

    // 3. Connection & volume identity verification.
    match &assessment.match_state {
        IdentityMatchState::Verified { .. } => Ok(()),
        IdentityMatchState::Unregistered { .. } => match identity_req {
            IdentityRequirement::AllowUnregistered => Ok(()),
            IdentityRequirement::RequireVerified => Err(DbError::InvalidInput(format!(
                "storage '{}' has no registered volume_id (Unregistered); register its .wing-volume-id before strict write operations (Fail Closed)",
                st.id
            ))),
        },
        IdentityMatchState::Unmounted => Err(DbError::InvalidInput(format!(
            "storage '{}' has no mount registered for host '{}' (Fail Closed)",
            st.id, assessment.host_id
        ))),
        IdentityMatchState::Unobserved => Err(DbError::InvalidInput(format!(
            "storage '{}' on host '{}' is unobserved; run a live probe first (Fail Closed)",
            st.id, assessment.host_id
        ))),
        IdentityMatchState::Offline => Err(DbError::InvalidInput(format!(
            "storage '{}' on host '{}' is offline/inaccessible (Fail Closed)",
            st.id, assessment.host_id
        ))),
        IdentityMatchState::Failed => Err(DbError::InvalidInput(format!(
            "storage '{}' on host '{}' probe failed (Fail Closed)",
            st.id, assessment.host_id
        ))),
        IdentityMatchState::MissingMarker { expected_id } => Err(DbError::InvalidInput(format!(
            "storage '{}' on host '{}' is missing .wing-volume-id marker (expected '{}'; Fail Closed)",
            st.id, assessment.host_id, expected_id
        ))),
        IdentityMatchState::Mismatch {
            expected_id,
            detected_id,
        } => Err(DbError::InvalidInput(format!(
            "storage '{}' on host '{}' volume_id mismatch (expected '{}', detected '{}'; Fail Closed)",
            st.id, assessment.host_id, expected_id, detected_id
        ))),
    }
}

impl Database {
    pub fn upsert_storage(
        &self,
        s: &StorageConfig,
        host: &str,
        status: StorageStatus,
    ) -> DbResult<()> {
        self.upsert_storage_config(s, status == StorageStatus::Retired)?;
        self.upsert_storage_mount(&s.id, host, &s.root)?;
        if status != StorageStatus::Retired {
            self.probe_mount_live(&s.id, host, false)?;
        }
        Ok(())
    }

    pub fn get_storage_volume_id(&self, id: &str) -> DbResult<Option<String>> {
        Ok(self.get_storage_config(id)?.and_then(|s| s.volume_id))
    }

    /// Insert or update a host record in `hosts` using UTC nanosecond timestamps.
    pub fn upsert_host(&self, host_id: &str, name: &str, os: &str) -> DbResult<()> {
        let host_id = validate_exact_identifier("host_id", host_id)?;
        let name = normalize_non_empty("host name", name)?;
        let os = normalize_non_empty("host os", os)?;
        let now = now_utc_ns()?;
        self.conn.execute(
            "INSERT INTO hosts (id, name, os, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4)
             ON CONFLICT(id) DO UPDATE SET
               name = excluded.name,
               os = excluded.os,
               updated_at = excluded.updated_at",
            params![host_id, name, os, now],
        )?;
        Ok(())
    }

    /// Resolve a public storage name (`id`) to its internal integer `storage_key`.
    pub fn resolve_storage_key(&self, storage_id: &str) -> DbResult<Option<i64>> {
        lookup_storage_key(&self.conn, storage_id)
            .optional()
            .map_err(Into::into)
    }

    /// Resolve an internal integer `storage_key` back to its public storage name (`id`).
    pub fn resolve_storage_id(&self, storage_key: i64) -> DbResult<Option<String>> {
        self.conn
            .query_row(
                "SELECT id FROM storage_config WHERE storage_key = ?1",
                params![storage_key],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    /// Fetch `storage_config` by public `id`.
    pub fn get_storage_config(&self, storage_id: &str) -> DbResult<Option<StorageConfigRow>> {
        self.conn
            .query_row(
                "SELECT storage_key, id, media_type, tier, volume_id, created_at, updated_at,
                        access_mode, backup_mode, failure_domain, priority, backup_domain, retired
                 FROM storage_config WHERE id = ?1",
                params![storage_id],
                row_to_storage_config,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Fetch `storage_config` by internal `storage_key`.
    pub fn get_storage_config_by_key(&self, storage_key: i64) -> DbResult<Option<StorageConfigRow>> {
        self.conn
            .query_row(
                "SELECT storage_key, id, media_type, tier, volume_id, created_at, updated_at,
                        access_mode, backup_mode, failure_domain, priority, backup_domain, retired
                 FROM storage_config WHERE storage_key = ?1",
                params![storage_key],
                row_to_storage_config,
            )
            .optional()
            .map_err(Into::into)
    }

    /// List all configured storages ordered by `storage_key ASC`.
    pub fn list_storage_configs(&self) -> DbResult<Vec<StorageConfigRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT storage_key, id, media_type, tier, volume_id, created_at, updated_at,
                    access_mode, backup_mode, failure_domain, priority, backup_domain, retired
             FROM storage_config ORDER BY storage_key ASC",
        )?;
        let rows = stmt
            .query_map([], row_to_storage_config)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Fetch read-only historical location/online metadata from `legacy_location`, if any.
    pub fn get_legacy_location(&self, storage_key: i64) -> DbResult<Option<LegacyLocationRow>> {
        self.conn
            .query_row(
                "SELECT storage_key, root_path, status, last_seen_at
                 FROM legacy_location WHERE storage_key = ?1",
                params![storage_key],
                |r| {
                    Ok(LegacyLocationRow {
                        storage_key: r.get(0)?,
                        root_path: r.get(1)?,
                        status: r.get(2)?,
                        last_seen_at: r.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    /// Insert or update `storage_config` for `cfg`, returning its stable integer `storage_key`.
    ///
    /// - Preserves existing `storage_key` and never physically deletes or renames `id`.
    /// - Never clears an already-registered `volume_id` when `cfg.volume_id` is `None`.
    /// - Refuses to silently overwrite a DIFFERENT registered `volume_id` (Fail Closed;
    ///   use `reregister_storage_volume_id` explicitly).
    /// - Changing `retired` or setting initial `volume_id` fires the `invalidate_identity`
    ///   trigger, clearing stale `mount_probe` rows across all hosts.
    pub fn upsert_storage_config(&self, cfg: &StorageConfig, retired: bool) -> DbResult<i64> {
        let storage_id = validate_exact_identifier("storage id", &cfg.id)?;
        let cfg_vid = cfg
            .volume_id
            .as_deref()
            .map(normalize_volume_id)
            .transpose()?;
        let now = now_utc_ns()?;
        let priority = cfg.effective_priority();
        let retired_int: i64 = i64::from(retired);

        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let existing: Option<(i64, Option<String>, i64)> = tx
            .query_row(
                "SELECT storage_key, volume_id, retired FROM storage_config WHERE id = ?1",
                params![storage_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;

        let storage_key = if let Some((key, existing_vid, existing_retired)) = existing {
            let effective_vid = match (existing_vid.clone(), cfg_vid) {
                (Some(old), Some(new)) if old != new => {
                    return Err(DbError::InvalidInput(format!(
                        "refusing to silently overwrite registered volume_id for storage '{}' (registered '{}', config '{}'); use explicit reregister_storage_volume_id",
                        storage_id, old, new
                    )));
                }
                (Some(old), _) => Some(old),
                (None, new) => new,
            };
            let identity_changed = effective_vid != existing_vid || retired_int != existing_retired;
            tx.execute(
                "UPDATE storage_config
                 SET media_type = ?1,
                     tier = ?2,
                     volume_id = ?3,
                     updated_at = ?4,
                     access_mode = ?5,
                     backup_mode = ?6,
                     failure_domain = COALESCE(?7, failure_domain),
                     priority = ?8,
                     backup_domain = ?9,
                     retired = ?10
                 WHERE storage_key = ?11",
                params![
                    cfg.media.as_str(),
                    cfg.tier.as_str(),
                    effective_vid,
                    now,
                    cfg.access_mode.as_str(),
                    cfg.backup_mode.as_str(),
                    cfg.failure_domain,
                    priority,
                    cfg.backup_domain,
                    retired_int,
                    key,
                ],
            )?;
            if identity_changed {
                bump_storage_probe_epoch(&tx)?;
            }
            key
        } else {
            tx.execute(
                "INSERT INTO storage_config (
                    id, media_type, tier, volume_id, created_at, updated_at,
                    access_mode, backup_mode, failure_domain, priority, backup_domain, retired
                 )
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    storage_id,
                    cfg.media.as_str(),
                    cfg.tier.as_str(),
                    cfg_vid,
                    now,
                    cfg.access_mode.as_str(),
                    cfg.backup_mode.as_str(),
                    cfg.failure_domain,
                    priority,
                    cfg.backup_domain,
                    retired_int,
                ],
            )?;
            tx.last_insert_rowid()
        };

        bump_catalog_generation(&tx)?;
        tx.commit()?;
        Ok(storage_key)
    }

    /// Explicitly retire or un-retire a storage (triggers `invalidate_identity` on change).
    pub fn set_storage_retired(&self, storage_id: &str, retired: bool) -> DbResult<i64> {
        let storage_id = validate_exact_identifier("storage id", storage_id)?;
        let now = now_utc_ns()?;
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let (key, prev_retired): (i64, i64) = tx
            .query_row(
                "SELECT storage_key, retired FROM storage_config WHERE id = ?1",
                params![storage_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .ok_or_else(|| DbError::InvalidInput(format!("unknown storage '{storage_id}'")))?;
        let next_retired = i64::from(retired);
        tx.execute(
            "UPDATE storage_config SET retired = ?1, updated_at = ?2 WHERE storage_key = ?3",
            params![next_retired, now, key],
        )?;
        if next_retired != prev_retired {
            bump_storage_probe_epoch(&tx)?;
            bump_catalog_generation(&tx)?;
        }
        tx.commit()?;
        Ok(key)
    }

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

    fn commit_volume_id_if_mount_unchanged(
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

    /// Upsert a host-specific mount path in `storage_mounts`.
    ///
    /// Changing `root_path` fires the `invalidate_path` trigger, deleting `mount_probe`
    /// for `(storage_key, host_id)` so the host returns to `Unobserved`.
    pub fn upsert_storage_mount(
        &self,
        storage_id: &str,
        host_id: &str,
        root_path: &Path,
    ) -> DbResult<i64> {
        let storage_id = validate_exact_identifier("storage id", storage_id)?;
        let host_id = validate_exact_identifier("host_id", host_id)?;
        let root_str = root_path.to_string_lossy();
        if root_str.trim().is_empty() {
            return Err(DbError::InvalidInput("mount root_path must not be empty".into()));
        }
        let now = now_utc_ns()?;
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let key = require_storage_key(&tx, storage_id)?;
        let prev_root: Option<String> = tx
            .query_row(
                "SELECT root_path FROM storage_mounts WHERE storage_key = ?1 AND host_id = ?2",
                params![key, host_id],
                |r| r.get(0),
            )
            .optional()?;
        tx.execute(
            "INSERT INTO storage_mounts (storage_key, host_id, root_path, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4)
             ON CONFLICT(storage_key, host_id) DO UPDATE SET
               root_path = excluded.root_path,
               updated_at = excluded.updated_at",
            params![key, host_id, root_str.as_ref(), now],
        )?;
        if prev_root.as_deref() != Some(root_str.as_ref()) {
            bump_storage_probe_epoch(&tx)?;
        }
        tx.commit()?;
        Ok(key)
    }

    /// Resolve a mount strictly for `(storage_id, host_id)`.
    /// Never falls back to another host's mount or `legacy_location`.
    pub fn get_storage_mount(
        &self,
        storage_id: &str,
        host_id: &str,
    ) -> DbResult<Option<StorageMountRow>> {
        self.conn
            .query_row(
                "SELECT m.storage_key, c.id, m.host_id, m.root_path, m.created_at, m.updated_at
                 FROM storage_mounts m
                 JOIN storage_config c ON c.storage_key = m.storage_key
                 WHERE c.id = ?1 AND m.host_id = ?2",
                params![storage_id, host_id],
                |r| {
                    Ok(StorageMountRow {
                        storage_key: r.get(0)?,
                        storage_id: r.get(1)?,
                        host_id: r.get(2)?,
                        root_path: PathBuf::from(r.get::<_, String>(3)?),
                        created_at: r.get(4)?,
                        updated_at: r.get(5)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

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

    /// Perform a fresh live probe right before an operation and enforce Fail-Closed
    /// authorization (`policy` + `identity_req` + `probe_id` + `sealed`).
    ///
    /// When `dry_run` is `true`, performs ZERO DB writes.
    pub fn verify_live_for_operation(
        &self,
        storage_id: &str,
        host_id: &str,
        policy: StoragePolicy,
        identity_req: IdentityRequirement,
        sealed: bool,
        dry_run: bool,
    ) -> DbResult<MountAssessment> {
        let assessment = self.probe_mount_live(storage_id, host_id, dry_run)?;
        let probe_id = assessment.probe_id.as_deref().unwrap_or("");
        authorize_storage_operation(&assessment, probe_id, policy, identity_req, sealed)?;
        Ok(assessment)
    }
}

fn row_to_storage_config(r: &rusqlite::Row<'_>) -> rusqlite::Result<StorageConfigRow> {
    Ok(StorageConfigRow {
        storage_key: r.get(0)?,
        id: r.get(1)?,
        media_type: r.get(2)?,
        tier: r.get(3)?,
        volume_id: r.get(4)?,
        created_at: r.get(5)?,
        updated_at: r.get(6)?,
        access_mode: r.get(7)?,
        backup_mode: r.get(8)?,
        failure_domain: r.get(9)?,
        priority: r.get(10)?,
        backup_domain: r.get(11)?,
        retired: r.get::<_, i64>(12)? != 0,
    })
}

/// Validate that a catalog relative path is safe, normalized (`/`-separated), and cannot escape
/// its managed storage root via absolute paths, drive letters, backslashes, NUL bytes, or `..`.
pub(crate) fn validate_safe_rel_path(rel_path: &str) -> DbResult<()> {
    if rel_path.is_empty()
        || rel_path.len() > 4096
        || rel_path.starts_with('/')
        || rel_path.starts_with('\\')
        || rel_path.contains('\0')
        || rel_path.contains('\\')
        || rel_path.contains(':')
    {
        return Err(DbError::InvalidInput(format!(
            "unsafe rel_path '{rel_path}'"
        )));
    }
    for comp in rel_path.split('/') {
        if comp.is_empty() || comp == "." || comp == ".." {
            return Err(DbError::InvalidInput(format!(
                "unsafe path component in rel_path '{rel_path}'"
            )));
        }
    }
    Ok(())
}

/// Returns `true` if `meta` (obtained via `fs::symlink_metadata`) represents a symlink or
/// Windows reparse point (including NTFS junctions and volume mount points).
pub(crate) fn is_symlink_or_reparse(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

/// Validate `rel_path` and verify that every existing ancestor (and the target itself, if it
/// exists) under `root` is NOT a symlink or Windows reparse point (NTFS junction) and
/// canonicalizes strictly inside the canonicalized `root`.
///
/// - When `must_exist == true`, fails closed if the target path does not exist.
/// - When `must_exist == false`, stops checking once a non-existent component is reached (so it
///   can be called safely before `create_dir_all` or before `try_exists` in `verify`).
pub(crate) fn ensure_path_contained_in_root(
    root: &Path,
    rel_path: &str,
    must_exist: bool,
) -> DbResult<PathBuf> {
    validate_safe_rel_path(rel_path)?;
    let canon_root = std::fs::canonicalize(root).map_err(|e| {
        DbError::InvalidInput(format!(
            "refusing path '{rel_path}': cannot canonicalize approved storage root '{}': {e}",
            root.display()
        ))
    })?;

    let comps: Vec<&str> = rel_path.split('/').collect();
    let mut cur = root.to_path_buf();
    for (idx, comp) in comps.iter().enumerate() {
        let is_last = idx + 1 == comps.len();
        cur.push(comp);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if is_symlink_or_reparse(&meta) {
                    return Err(DbError::InvalidInput(format!(
                        "refusing path '{rel_path}': component '{}' is a symlink or reparse point",
                        cur.display()
                    )));
                }
                if !is_last && !meta.is_dir() {
                    return Err(DbError::InvalidInput(format!(
                        "refusing path '{rel_path}': ancestor '{}' is not a directory",
                        cur.display()
                    )));
                }
                let canon_cur = std::fs::canonicalize(&cur).map_err(|e| {
                    DbError::InvalidInput(format!(
                        "refusing path '{rel_path}': cannot canonicalize '{}': {e}",
                        cur.display()
                    ))
                })?;
                if !canon_cur.starts_with(&canon_root) {
                    return Err(DbError::InvalidInput(format!(
                        "refusing path '{rel_path}': '{}' resolves outside approved storage root '{}'",
                        cur.display(),
                        canon_root.display()
                    )));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if must_exist {
                    return Err(DbError::InvalidInput(format!(
                        "path not found inside approved storage root: '{}'",
                        cur.display()
                    )));
                }
                break;
            }
            Err(e) => {
                return Err(DbError::InvalidInput(format!(
                    "refusing path '{rel_path}': cannot inspect '{}': {e}",
                    cur.display()
                )));
            }
        }
    }

    Ok(root.join(rel_path))
}

#[cfg(test)]
mod tests;
