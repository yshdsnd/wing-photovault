//! Extensible per-domain v10 -> v11 converters and verifiers.
//!
//! Covers integrated D2, D3a, D3b, D4, D5, D6, D7, D8, and D10a domains, plus explicit
//! fail-closed gates for pending domains (D9 retention #71, D10b recover #72) so unsupported
//! data is NEVER silently dropped or reported as migrated.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use wing_photovault_db::v11::metadata::{CaptureOverrideValue, MetadataField, MetadataValue};
use wing_photovault_db::v11::time::{
    extract_matching_exif_offset, format_utc_ns, is_valid_capture_timestamp,
    parse_optional_v10_management_timestamp, parse_strict_v10_management_timestamp,
    TimeFieldLocation,
};

use crate::error::{
    MigrationError, MigrationErrorKind, MigrationResult, MigrationStage, RowLocation,
};

/// Implementation coverage status for each migration domain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DomainStatus {
    Implemented,
    PendingGate { issue: String, reason: String },
}

/// Summary produced by a domain converter + verifier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DomainReport {
    pub id: String,
    pub label: String,
    pub status: DomainStatus,
    pub rows_converted: u64,
    pub verified: bool,
    pub notes: Vec<String>,
}

/// Shared conversion context passed to every registered domain converter.
pub struct ConvertContext<'a> {
    pub src: &'a Connection,
    pub dst: &'a Connection,
    /// Mapping from v10 public storage `id` (TEXT) to v11 internal `storage_key` (i64),
    /// assigned in BINARY ascending order starting at 1.
    pub storage_keys: BTreeMap<String, i64>,
    /// Optional dry-run flag (when true, converters validate without expecting publication).
    pub dry_run: bool,
}

/// Shared verification context passed to every registered domain verifier.
pub struct VerifyContext<'a> {
    pub src: &'a Connection,
    pub dst: &'a Connection,
    pub storage_keys: &'a BTreeMap<String, i64>,
}

/// Trait implemented by each domain converter/verifier so D9, D10b, and D11b can add
/// domain support cleanly without rewriting the migration engine.
pub trait MigrationDomain: Send + Sync {
    fn id(&self) -> &'static str;
    fn label(&self) -> &'static str;
    fn status(&self) -> DomainStatus;
    fn convert(&self, ctx: &mut ConvertContext<'_>) -> MigrationResult<(u64, Vec<String>)>;
    fn verify(&self, ctx: &VerifyContext<'_>) -> MigrationResult<Vec<String>>;
}

/// Return the default ordered list of migration domains for D11a.
///
/// Order respects foreign-key dependencies:
/// 1. D9 Retention fail-closed gate (rejects unsupported retention rows early)
/// 2. D2 Meta (`source_migrations`, `catalog_meta`)
/// 3. D3a Storage & Hosts (`storage_config`, `legacy_location`, `hosts`, `storage_mounts`)
/// 4. D4 Contents & Assets (`contents`, `assets`, `asset_contents`, `asset_redirects`)
/// 5. D7 Scan Runs & Files (`scan_runs`, `files`) + D8 transfer metadata columns
/// 6. D5 Metadata (`content_metadata`, `chosen`, `metadata_overrides`, `assets.captured_offset_minutes`)
/// 7. D6 Summary Cache discard & curation check
/// 8. D10a Operation Journal (`journal_history`, `journal_pending`)
/// 9. D2 Sequences (`sqlite_sequence` high-water marks)
/// 10. D10b Recover pending gate (informational; unfinished ops already rejected in ValidateSource)
pub fn default_domains() -> Vec<Box<dyn MigrationDomain>> {
    vec![
        Box::new(D9RetentionGateDomain),
        Box::new(D2MetaDomain),
        Box::new(D3aStorageDomain),
        Box::new(D4AssetsDomain),
        Box::new(D7D8ScanFilesDomain),
        Box::new(D5MetadataDomain),
        Box::new(D6CurationCacheDomain),
        Box::new(D10aJournalDomain),
        Box::new(D2SequenceDomain),
        Box::new(D10bRecoverGateDomain),
    ]
}

fn map_sqlite(stage: MigrationStage) -> impl FnOnce(rusqlite::Error) -> MigrationError {
    move |e| MigrationError::new(stage, MigrationErrorKind::Sqlite(e))
}

fn parse_req_ts(table: &str, column: &str, row_id: &str, raw: &str) -> MigrationResult<i64> {
    let loc = TimeFieldLocation::new(table, column, row_id);
    parse_strict_v10_management_timestamp(raw, &loc).map_err(|e| {
        MigrationError::new(
            MigrationStage::ConvertDomains,
            MigrationErrorKind::ConversionFailure {
                location: RowLocation::new(table, column, row_id),
                reason: e.to_string(),
            },
        )
    })
}

fn parse_opt_ts(
    table: &str,
    column: &str,
    row_id: &str,
    raw: Option<&str>,
) -> MigrationResult<Option<i64>> {
    let loc = TimeFieldLocation::new(table, column, row_id);
    parse_optional_v10_management_timestamp(raw, &loc).map_err(|e| {
        MigrationError::new(
            MigrationStage::ConvertDomains,
            MigrationErrorKind::ConversionFailure {
                location: RowLocation::new(table, column, row_id),
                reason: e.to_string(),
            },
        )
    })
}

fn read_sqlite_sequence_opt(
    conn: &Connection,
    table_name: &str,
    stage: MigrationStage,
) -> MigrationResult<Option<i64>> {
    let has_seq_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'sqlite_sequence')",
            [],
            |r| r.get(0),
        )
        .map_err(map_sqlite(stage))?;
    if !has_seq_table {
        return Ok(None);
    }

    let mut stmt = conn
        .prepare("SELECT typeof(seq), seq FROM sqlite_sequence WHERE name = ?1 LIMIT 2")
        .map_err(map_sqlite(stage))?;
    let mut rows = stmt.query(params![table_name]).map_err(map_sqlite(stage))?;

    let mut found: Vec<(String, rusqlite::types::Value)> = Vec::new();
    while let Some(r) = rows.next().map_err(map_sqlite(stage))? {
        found.push((
            r.get(0).map_err(map_sqlite(stage))?,
            r.get(1).map_err(map_sqlite(stage))?,
        ));
    }

    if found.len() > 1 {
        return Err(MigrationError::new(
            stage,
            MigrationErrorKind::ConversionFailure {
                location: RowLocation::new("sqlite_sequence", "name", table_name),
                reason: format!(
                    "duplicate sqlite_sequence entries found for table '{table_name}'"
                ),
            },
        ));
    }

    match found.into_iter().next() {
        None => Ok(None),
        Some((ty, rusqlite::types::Value::Integer(n))) if ty == "integer" => Ok(Some(n)),
        Some((ty, _)) => Err(MigrationError::new(
            stage,
            MigrationErrorKind::ConversionFailure {
                location: RowLocation::new("sqlite_sequence", "seq", table_name),
                reason: format!(
                    "invalid sqlite_sequence.seq storage type '{ty}' (expected integer)"
                ),
            },
        )),
    }
}

fn verify_err(domain: &str, reason: impl Into<String>) -> MigrationError {
    MigrationError::new(
        MigrationStage::VerifyTarget,
        MigrationErrorKind::VerificationFailure {
            domain: domain.to_string(),
            reason: reason.into(),
        },
    )
}

// ---------------------------------------------------------------------------
// D9 Retention Gate (Pending #71)
// ---------------------------------------------------------------------------

struct D9RetentionGateDomain;

impl MigrationDomain for D9RetentionGateDomain {
    fn id(&self) -> &'static str {
        "D9_retention"
    }

    fn label(&self) -> &'static str {
        "Retention (trash_records / quarantine_records -> retention_history / retained)"
    }

    fn status(&self) -> DomainStatus {
        DomainStatus::PendingGate {
            issue: "#71 / #74".to_string(),
            reason: "D9 retention conversion is not yet integrated on develop/v11; fails closed if any trash_records or quarantine_records exist".to_string(),
        }
    }

    fn convert(&self, ctx: &mut ConvertContext<'_>) -> MigrationResult<(u64, Vec<String>)> {
        let stage = MigrationStage::ConvertDomains;
        let trash_count: i64 = ctx
            .src
            .query_row("SELECT COUNT(*) FROM trash_records", [], |r| r.get(0))
            .map_err(map_sqlite(stage))?;
        let quarantine_count: i64 = ctx
            .src
            .query_row("SELECT COUNT(*) FROM quarantine_records", [], |r| r.get(0))
            .map_err(map_sqlite(stage))?;

        let trash_seq = read_sqlite_sequence_opt(ctx.src, "trash_records", stage)?.unwrap_or(0);
        let quarantine_seq =
            read_sqlite_sequence_opt(ctx.src, "quarantine_records", stage)?.unwrap_or(0);
        let has_retention_seq = i64::from(trash_seq > 0) + i64::from(quarantine_seq > 0);

        if trash_count > 0 || quarantine_count > 0 || has_retention_seq > 0 {
            return Err(MigrationError::new(
                stage,
                MigrationErrorKind::UnsupportedDomain {
                    domain: self.id().to_string(),
                    reason: format!(
                        "source contains unsupported D9 retention state (trash_records={trash_count}, quarantine_records={quarantine_count}, retention_sequences={has_retention_seq}); refusing to drop or treat as migrated until D9 (#71) / D11b (#74) is integrated"
                    ),
                },
            ));
        }

        Ok((
            0,
            vec!["verified 0 rows in trash_records and quarantine_records (D9 pending)".to_string()],
        ))
    }

    fn verify(&self, ctx: &VerifyContext<'_>) -> MigrationResult<Vec<String>> {
        let stage = MigrationStage::VerifyTarget;
        let hist: i64 = ctx
            .dst
            .query_row("SELECT COUNT(*) FROM retention_history", [], |r| r.get(0))
            .map_err(map_sqlite(stage))?;
        let ret: i64 = ctx
            .dst
            .query_row("SELECT COUNT(*) FROM retained", [], |r| r.get(0))
            .map_err(map_sqlite(stage))?;
        if hist != 0 || ret != 0 {
            return Err(verify_err(
                self.id(),
                format!("expected 0 retention rows while D9 is pending, found history={hist}, retained={ret}"),
            ));
        }
        Ok(vec!["retention_history=0, retained=0".to_string()])
    }
}

// ---------------------------------------------------------------------------
// D2 Meta (source_migrations, catalog_meta)
// ---------------------------------------------------------------------------

struct D2MetaDomain;

impl MigrationDomain for D2MetaDomain {
    fn id(&self) -> &'static str {
        "D2_meta"
    }

    fn label(&self) -> &'static str {
        "Schema & Catalog Metadata (schema_migrations -> source_migrations, catalog_meta)"
    }

    fn status(&self) -> DomainStatus {
        DomainStatus::Implemented
    }

    fn convert(&self, ctx: &mut ConvertContext<'_>) -> MigrationResult<(u64, Vec<String>)> {
        let stage = MigrationStage::ConvertDomains;
        let mut count = 0u64;

        {
            let mut stmt = ctx
                .src
                .prepare("SELECT version, name, applied_at FROM schema_migrations ORDER BY version ASC")
                .map_err(map_sqlite(stage))?;
            let mut ins = ctx
                .dst
                .prepare("INSERT INTO source_migrations (version, name, applied_at) VALUES (?1, ?2, ?3)")
                .map_err(map_sqlite(stage))?;
            let mut rows = stmt.query([]).map_err(map_sqlite(stage))?;
            while let Some(r) = rows.next().map_err(map_sqlite(stage))? {
                let ver: i64 = r.get(0).map_err(map_sqlite(stage))?;
                let name: String = r.get(1).map_err(map_sqlite(stage))?;
                let applied_at: String = r.get(2).map_err(map_sqlite(stage))?;
                ins.execute(params![ver, name, applied_at])
                    .map_err(map_sqlite(stage))?;
                count += 1;
            }
        }

        {
            let mut stmt = ctx
                .src
                .prepare("SELECT key, value, updated_at FROM catalog_meta ORDER BY key ASC")
                .map_err(map_sqlite(stage))?;
            let mut rows = stmt.query([]).map_err(map_sqlite(stage))?;
            while let Some(r) = rows.next().map_err(map_sqlite(stage))? {
                let key: String = r.get(0).map_err(map_sqlite(stage))?;
                let value: String = r.get(1).map_err(map_sqlite(stage))?;
                let updated_at: String = r.get(2).map_err(map_sqlite(stage))?;

                if matches!(
                    key.as_str(),
                    "schema_version" | "retention_seq.trash" | "retention_seq.quarantine"
                ) {
                    return Err(MigrationError::new(
                        stage,
                        MigrationErrorKind::ConversionFailure {
                            location: RowLocation::new("catalog_meta", "key", &key),
                            reason: format!(
                                "reserved v11 catalog_meta key '{key}' already exists in v10 source"
                            ),
                        },
                    ));
                }

                if key == "catalog_generation" {
                    let parsed: i64 = value.parse().map_err(|_| {
                        MigrationError::new(
                            stage,
                            MigrationErrorKind::ConversionFailure {
                                location: RowLocation::new("catalog_meta", "value", &key),
                                reason: format!("invalid catalog_generation '{value}'"),
                            },
                        )
                    })?;
                    if parsed < 1 {
                        return Err(MigrationError::new(
                            stage,
                            MigrationErrorKind::ConversionFailure {
                                location: RowLocation::new("catalog_meta", "value", &key),
                                reason: format!("catalog_generation must be >= 1, got {parsed}"),
                            },
                        ));
                    }
                    ctx.dst
                        .execute(
                            "UPDATE catalog_meta SET value = ?1, updated_at = ?2 WHERE key = 'catalog_generation'",
                            params![value, updated_at],
                        )
                        .map_err(map_sqlite(stage))?;
                } else {
                    ctx.dst
                        .execute(
                            "INSERT INTO catalog_meta (key, value, updated_at) VALUES (?1, ?2, ?3)",
                            params![key, value, updated_at],
                        )
                        .map_err(map_sqlite(stage))?;
                }
                count += 1;
            }
        }

        Ok((count, vec![format!("migrated {count} metadata row(s)")]))
    }

    fn verify(&self, ctx: &VerifyContext<'_>) -> MigrationResult<Vec<String>> {
        let stage = MigrationStage::VerifyTarget;
        let src_migs: Vec<(i64, String, String)> = ctx
            .src
            .prepare("SELECT version, name, applied_at FROM schema_migrations ORDER BY version ASC")
            .map_err(map_sqlite(stage))?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(map_sqlite(stage))?
            .collect::<Result<_, _>>()
            .map_err(map_sqlite(stage))?;
        let dst_migs: Vec<(i64, String, String)> = ctx
            .dst
            .prepare("SELECT version, name, applied_at FROM source_migrations ORDER BY version ASC")
            .map_err(map_sqlite(stage))?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(map_sqlite(stage))?
            .collect::<Result<_, _>>()
            .map_err(map_sqlite(stage))?;
        if src_migs != dst_migs {
            return Err(verify_err(self.id(), "source_migrations mismatch against v10 schema_migrations"));
        }

        let schema_ver: String = ctx
            .dst
            .query_row(
                "SELECT value FROM catalog_meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .map_err(map_sqlite(stage))?;
        if schema_ver != "11" {
            return Err(verify_err(
                self.id(),
                format!("expected catalog_meta.schema_version='11', got '{schema_ver}'"),
            ));
        }

        Ok(vec![format!("source_migrations={} verified", dst_migs.len())])
    }
}

// ---------------------------------------------------------------------------
// D3a Storage & Hosts
// ---------------------------------------------------------------------------

struct D3aStorageDomain;

impl MigrationDomain for D3aStorageDomain {
    fn id(&self) -> &'static str {
        "D3a_storage"
    }

    fn label(&self) -> &'static str {
        "Storages & Hosts (storages -> storage_config + legacy_location, hosts, storage_mounts)"
    }

    fn status(&self) -> DomainStatus {
        DomainStatus::Implemented
    }

    fn convert(&self, ctx: &mut ConvertContext<'_>) -> MigrationResult<(u64, Vec<String>)> {
        let stage = MigrationStage::ConvertDomains;
        let mut count = 0u64;

        // 1. storages -> storage_config + legacy_location (BINARY ASC id -> 1..=N)
        {
            let mut stmt = ctx
                .src
                .prepare(
                    "SELECT id, root_path, media_type, tier, volume_id, last_seen_at,
                            created_at, updated_at, access_mode, backup_mode, status,
                            failure_domain, priority, backup_domain
                     FROM storages
                     ORDER BY id COLLATE BINARY ASC",
                )
                .map_err(map_sqlite(stage))?;
            let mut ins_cfg = ctx
                .dst
                .prepare(
                    "INSERT INTO storage_config (
                        storage_key, id, media_type, tier, volume_id,
                        created_at, updated_at, access_mode, backup_mode,
                        failure_domain, priority, backup_domain, retired
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                )
                .map_err(map_sqlite(stage))?;
            let mut ins_leg = ctx
                .dst
                .prepare(
                    "INSERT INTO legacy_location (storage_key, root_path, status, last_seen_at)
                     VALUES (?1, ?2, ?3, ?4)",
                )
                .map_err(map_sqlite(stage))?;

            let mut rows = stmt.query([]).map_err(map_sqlite(stage))?;
            let mut next_key = 1i64;
            while let Some(r) = rows.next().map_err(map_sqlite(stage))? {
                let id: String = r.get(0).map_err(map_sqlite(stage))?;
                let root_path: String = r.get(1).map_err(map_sqlite(stage))?;
                let media_type: String = r.get(2).map_err(map_sqlite(stage))?;
                let tier: String = r.get(3).map_err(map_sqlite(stage))?;
                let volume_id: Option<String> = r.get(4).map_err(map_sqlite(stage))?;
                let last_seen_raw: Option<String> = r.get(5).map_err(map_sqlite(stage))?;
                let created_raw: String = r.get(6).map_err(map_sqlite(stage))?;
                let updated_raw: String = r.get(7).map_err(map_sqlite(stage))?;
                let access_mode: String = r.get(8).map_err(map_sqlite(stage))?;
                let backup_mode: String = r.get(9).map_err(map_sqlite(stage))?;
                let status: String = r.get(10).map_err(map_sqlite(stage))?;
                let failure_domain: Option<String> = r.get(11).map_err(map_sqlite(stage))?;
                let priority: i64 = r.get(12).map_err(map_sqlite(stage))?;
                let backup_domain: Option<String> = r.get(13).map_err(map_sqlite(stage))?;

                let created_at = parse_req_ts("storages", "created_at", &id, &created_raw)?;
                let updated_at = parse_req_ts("storages", "updated_at", &id, &updated_raw)?;
                let last_seen_at =
                    parse_opt_ts("storages", "last_seen_at", &id, last_seen_raw.as_deref())?;
                let retired: i64 = if status == "retired" { 1 } else { 0 };

                let storage_key = next_key;
                next_key += 1;
                ctx.storage_keys.insert(id.clone(), storage_key);

                ins_cfg
                    .execute(params![
                        storage_key,
                        id,
                        media_type,
                        tier,
                        volume_id,
                        created_at,
                        updated_at,
                        access_mode,
                        backup_mode,
                        failure_domain,
                        priority,
                        backup_domain,
                        retired,
                    ])
                    .map_err(map_sqlite(stage))?;
                ins_leg
                    .execute(params![storage_key, root_path, status, last_seen_at])
                    .map_err(map_sqlite(stage))?;
                count += 1;
            }
        }

        // 2. hosts -> hosts
        {
            let mut stmt = ctx
                .src
                .prepare("SELECT id, name, os, created_at, updated_at FROM hosts ORDER BY id ASC")
                .map_err(map_sqlite(stage))?;
            let mut ins = ctx
                .dst
                .prepare(
                    "INSERT INTO hosts (id, name, os, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                )
                .map_err(map_sqlite(stage))?;
            let mut rows = stmt.query([]).map_err(map_sqlite(stage))?;
            while let Some(r) = rows.next().map_err(map_sqlite(stage))? {
                let id: String = r.get(0).map_err(map_sqlite(stage))?;
                let name: String = r.get(1).map_err(map_sqlite(stage))?;
                let os: String = r.get(2).map_err(map_sqlite(stage))?;
                let created_raw: String = r.get(3).map_err(map_sqlite(stage))?;
                let updated_raw: String = r.get(4).map_err(map_sqlite(stage))?;
                let created_at = parse_req_ts("hosts", "created_at", &id, &created_raw)?;
                let updated_at = parse_req_ts("hosts", "updated_at", &id, &updated_raw)?;
                ins.execute(params![id, name, os, created_at, updated_at])
                    .map_err(map_sqlite(stage))?;
                count += 1;
            }
        }

        // 3. storage_mounts -> storage_mounts (mount_probe remains 0 rows)
        {
            let mut stmt = ctx
                .src
                .prepare(
                    "SELECT storage_id, host_id, root_path, created_at, updated_at
                     FROM storage_mounts ORDER BY storage_id ASC, host_id ASC",
                )
                .map_err(map_sqlite(stage))?;
            let mut ins = ctx
                .dst
                .prepare(
                    "INSERT INTO storage_mounts (storage_key, host_id, root_path, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                )
                .map_err(map_sqlite(stage))?;
            let mut rows = stmt.query([]).map_err(map_sqlite(stage))?;
            while let Some(r) = rows.next().map_err(map_sqlite(stage))? {
                let storage_id: String = r.get(0).map_err(map_sqlite(stage))?;
                let host_id: String = r.get(1).map_err(map_sqlite(stage))?;
                let root_path: String = r.get(2).map_err(map_sqlite(stage))?;
                let created_raw: String = r.get(3).map_err(map_sqlite(stage))?;
                let updated_raw: String = r.get(4).map_err(map_sqlite(stage))?;
                let row_id = format!("{storage_id}:{host_id}");
                let storage_key = *ctx.storage_keys.get(&storage_id).ok_or_else(|| {
                    MigrationError::new(
                        stage,
                        MigrationErrorKind::ConversionFailure {
                            location: RowLocation::new("storage_mounts", "storage_id", &row_id),
                            reason: format!("unknown storage_id '{storage_id}'"),
                        },
                    )
                })?;
                let created_at = parse_req_ts("storage_mounts", "created_at", &row_id, &created_raw)?;
                let updated_at = parse_req_ts("storage_mounts", "updated_at", &row_id, &updated_raw)?;
                ins.execute(params![storage_key, host_id, root_path, created_at, updated_at])
                    .map_err(map_sqlite(stage))?;
                count += 1;
            }
        }

        Ok((
            count,
            vec![format!(
                "storages={} (mount_probe initialized at 0)",
                ctx.storage_keys.len()
            )],
        ))
    }

    fn verify(&self, ctx: &VerifyContext<'_>) -> MigrationResult<Vec<String>> {
        let stage = MigrationStage::VerifyTarget;
        let src_storages: i64 = ctx
            .src
            .query_row("SELECT COUNT(*) FROM storages", [], |r| r.get(0))
            .map_err(map_sqlite(stage))?;
        let dst_cfg: i64 = ctx
            .dst
            .query_row("SELECT COUNT(*) FROM storage_config", [], |r| r.get(0))
            .map_err(map_sqlite(stage))?;
        let dst_leg: i64 = ctx
            .dst
            .query_row("SELECT COUNT(*) FROM legacy_location", [], |r| r.get(0))
            .map_err(map_sqlite(stage))?;
        let dst_probes: i64 = ctx
            .dst
            .query_row("SELECT COUNT(*) FROM mount_probe", [], |r| r.get(0))
            .map_err(map_sqlite(stage))?;
        if src_storages != dst_cfg || src_storages != dst_leg {
            return Err(verify_err(
                self.id(),
                format!("storage count mismatch: src={src_storages}, storage_config={dst_cfg}, legacy_location={dst_leg}"),
            ));
        }
        if dst_probes != 0 {
            return Err(verify_err(
                self.id(),
                format!("expected 0 mount_probe rows after migration, found {dst_probes}"),
            ));
        }
        Ok(vec![format!(
            "storage_config={dst_cfg}, legacy_location={dst_leg}, mount_probe=0"
        )])
    }
}

// ---------------------------------------------------------------------------
// D4 Contents, Assets, AssetContents
// ---------------------------------------------------------------------------

struct D4AssetsDomain;

impl MigrationDomain for D4AssetsDomain {
    fn id(&self) -> &'static str {
        "D4_assets"
    }

    fn label(&self) -> &'static str {
        "Contents, Assets & Unique Membership (contents, assets, asset_contents, asset_redirects)"
    }

    fn status(&self) -> DomainStatus {
        DomainStatus::Implemented
    }

    fn convert(&self, ctx: &mut ConvertContext<'_>) -> MigrationResult<(u64, Vec<String>)> {
        let stage = MigrationStage::ConvertDomains;
        let mut count = 0u64;

        // 1. contents -> contents
        {
            let mut stmt = ctx
                .src
                .prepare(
                    "SELECT id, hash_algo, hash_hex, byte_size, partial_hash, media_kind, format, created_at
                     FROM contents ORDER BY id ASC",
                )
                .map_err(map_sqlite(stage))?;
            let mut ins = ctx
                .dst
                .prepare(
                    "INSERT INTO contents (id, hash_algo, hash_hex, byte_size, partial_hash, media_kind, format, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                )
                .map_err(map_sqlite(stage))?;
            let mut rows = stmt.query([]).map_err(map_sqlite(stage))?;
            while let Some(r) = rows.next().map_err(map_sqlite(stage))? {
                let id: i64 = r.get(0).map_err(map_sqlite(stage))?;
                let hash_algo: String = r.get(1).map_err(map_sqlite(stage))?;
                let hash_hex: String = r.get(2).map_err(map_sqlite(stage))?;
                let byte_size: i64 = r.get(3).map_err(map_sqlite(stage))?;
                let partial_hash: Option<String> = r.get(4).map_err(map_sqlite(stage))?;
                let media_kind: String = r.get(5).map_err(map_sqlite(stage))?;
                let format: String = r.get(6).map_err(map_sqlite(stage))?;
                let created_raw: String = r.get(7).map_err(map_sqlite(stage))?;
                let created_at =
                    parse_req_ts("contents", "created_at", &id.to_string(), &created_raw)?;
                ins.execute(params![
                    id,
                    hash_algo,
                    hash_hex,
                    byte_size,
                    partial_hash,
                    media_kind,
                    format,
                    created_at
                ])
                .map_err(map_sqlite(stage))?;
                count += 1;
            }
        }

        // 2. assets -> assets (require non-NULL, non-empty, unique public_id; legacy_protected = 1)
        {
            let mut seen_public_ids: BTreeSet<String> = BTreeSet::new();
            let mut stmt = ctx
                .src
                .prepare(
                    "SELECT id, captured_at, captured_subsec, camera_make, camera_model, camera_serial,
                            lens_model_raw, lens_model, focal_length_mm, focal_length_35mm, f_number,
                            shutter_speed_s, shutter_speed_str, iso, exposure_bias, width, height,
                            orientation, gps_lat, gps_lon, duration_ms, fps,
                            rating, pick_status, is_favorite, hot_pinned,
                            created_at, updated_at, public_id
                     FROM assets ORDER BY id ASC",
                )
                .map_err(map_sqlite(stage))?;
            let mut ins = ctx
                .dst
                .prepare(
                    "INSERT INTO assets (
                        legacy_protected, id, captured_at, captured_subsec,
                        camera_make, camera_model, camera_serial, lens_model_raw, lens_model,
                        focal_length_mm, focal_length_35mm, f_number, shutter_speed_s, shutter_speed_str,
                        iso, exposure_bias, width, height, orientation, gps_lat, gps_lon,
                        duration_ms, fps, rating, pick_status, is_favorite, hot_pinned,
                        created_at, updated_at, public_id, captured_offset_minutes
                     ) VALUES (
                        1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                        ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, NULL
                     )",
                )
                .map_err(map_sqlite(stage))?;

            let mut rows = stmt.query([]).map_err(map_sqlite(stage))?;
            while let Some(r) = rows.next().map_err(map_sqlite(stage))? {
                let id: i64 = r.get(0).map_err(map_sqlite(stage))?;
                let id_str = id.to_string();
                let public_id_opt: Option<String> = r.get(28).map_err(map_sqlite(stage))?;
                let Some(public_id) = public_id_opt else {
                    return Err(MigrationError::new(
                        stage,
                        MigrationErrorKind::ConversionFailure {
                            location: RowLocation::new("assets", "public_id", &id_str),
                            reason: "NULL public_id cannot be migrated (wingpv-migrate never fabricates replacement public IDs)".to_string(),
                        },
                    ));
                };
                if public_id.is_empty() {
                    return Err(MigrationError::new(
                        stage,
                        MigrationErrorKind::ConversionFailure {
                            location: RowLocation::new("assets", "public_id", &id_str),
                            reason: "empty public_id is forbidden in Schema v11".to_string(),
                        },
                    ));
                }
                if !seen_public_ids.insert(public_id.clone()) {
                    return Err(MigrationError::new(
                        stage,
                        MigrationErrorKind::ConversionFailure {
                            location: RowLocation::new("assets", "public_id", &id_str),
                            reason: format!("duplicate public_id '{public_id}'"),
                        },
                    ));
                }

                let created_raw: String = r.get(26).map_err(map_sqlite(stage))?;
                let updated_raw: String = r.get(27).map_err(map_sqlite(stage))?;
                let created_at = parse_req_ts("assets", "created_at", &id_str, &created_raw)?;
                let updated_at = parse_req_ts("assets", "updated_at", &id_str, &updated_raw)?;

                ins.execute(params![
                    id,
                    r.get::<_, Option<String>>(1).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<String>>(2).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<String>>(3).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<String>>(4).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<String>>(5).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<String>>(6).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<String>>(7).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<f64>>(8).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<f64>>(9).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<f64>>(10).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<f64>>(11).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<String>>(12).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<i64>>(13).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<f64>>(14).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<i64>>(15).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<i64>>(16).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<i64>>(17).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<f64>>(18).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<f64>>(19).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<i64>>(20).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<f64>>(21).map_err(map_sqlite(stage))?,
                    r.get::<_, i64>(22).map_err(map_sqlite(stage))?,
                    r.get::<_, String>(23).map_err(map_sqlite(stage))?,
                    r.get::<_, i64>(24).map_err(map_sqlite(stage))?,
                    r.get::<_, i64>(25).map_err(map_sqlite(stage))?,
                    created_at,
                    updated_at,
                    public_id,
                ])
                .map_err(map_sqlite(stage))?;
                count += 1;
            }
        }

        // 3. asset_contents: build deduplicated (asset_id, content_id) from files and reject multi-parent.
        {
            let mut owners: BTreeMap<i64, (i64, i64)> = BTreeMap::new(); // content_id -> (asset_id, first_file_id)
            let mut stmt = ctx
                .src
                .prepare(
                    "SELECT id, asset_id, content_id FROM files
                     WHERE asset_id IS NOT NULL AND content_id IS NOT NULL
                     ORDER BY id ASC",
                )
                .map_err(map_sqlite(stage))?;
            let mut rows = stmt.query([]).map_err(map_sqlite(stage))?;
            while let Some(r) = rows.next().map_err(map_sqlite(stage))? {
                let file_id: i64 = r.get(0).map_err(map_sqlite(stage))?;
                let asset_id: i64 = r.get(1).map_err(map_sqlite(stage))?;
                let content_id: i64 = r.get(2).map_err(map_sqlite(stage))?;
                if let Some((prev_asset, prev_file)) = owners.get(&content_id) {
                    if *prev_asset != asset_id {
                        return Err(MigrationError::new(
                            stage,
                            MigrationErrorKind::ConversionFailure {
                                location: RowLocation::new("files", "asset_id", file_id.to_string()),
                                reason: format!(
                                    "content_id={content_id} has multiple parent assets ({prev_asset} via file#{prev_file} and {asset_id} via file#{file_id}); refusing to guess"
                                ),
                            },
                        ));
                    }
                } else {
                    owners.insert(content_id, (asset_id, file_id));
                }
            }

            let mut ins = ctx
                .dst
                .prepare("INSERT INTO asset_contents (asset_id, content_id) VALUES (?1, ?2)")
                .map_err(map_sqlite(stage))?;
            for (content_id, (asset_id, _)) in owners {
                ins.execute(params![asset_id, content_id])
                    .map_err(map_sqlite(stage))?;
                count += 1;
            }
        }

        Ok((count, vec![format!("migrated {count} content/asset/membership row(s)")]))
    }

    fn verify(&self, ctx: &VerifyContext<'_>) -> MigrationResult<Vec<String>> {
        let stage = MigrationStage::VerifyTarget;
        let src_contents: i64 = ctx
            .src
            .query_row("SELECT COUNT(*) FROM contents", [], |r| r.get(0))
            .map_err(map_sqlite(stage))?;
        let dst_contents: i64 = ctx
            .dst
            .query_row("SELECT COUNT(*) FROM contents", [], |r| r.get(0))
            .map_err(map_sqlite(stage))?;
        if src_contents != dst_contents {
            return Err(verify_err(
                self.id(),
                format!("contents count mismatch: src={src_contents}, dst={dst_contents}"),
            ));
        }

        let src_assets: i64 = ctx
            .src
            .query_row("SELECT COUNT(*) FROM assets", [], |r| r.get(0))
            .map_err(map_sqlite(stage))?;
        let dst_assets: i64 = ctx
            .dst
            .query_row("SELECT COUNT(*) FROM assets", [], |r| r.get(0))
            .map_err(map_sqlite(stage))?;
        if src_assets != dst_assets {
            return Err(verify_err(
                self.id(),
                format!("assets count mismatch: src={src_assets}, dst={dst_assets}"),
            ));
        }

        let unprotected: i64 = ctx
            .dst
            .query_row("SELECT COUNT(*) FROM assets WHERE legacy_protected != 1", [], |r| r.get(0))
            .map_err(map_sqlite(stage))?;
        if unprotected != 0 {
            return Err(verify_err(
                self.id(),
                format!("expected all migrated assets to have legacy_protected=1, found {unprotected} unprotected"),
            ));
        }

        let dst_memberships: i64 = ctx
            .dst
            .query_row("SELECT COUNT(*) FROM asset_contents", [], |r| r.get(0))
            .map_err(map_sqlite(stage))?;
        Ok(vec![format!(
            "contents={dst_contents}, assets={dst_assets}, asset_contents={dst_memberships}"
        )])
    }
}

// ---------------------------------------------------------------------------
// D7 & D8 Scan Runs and Files
// ---------------------------------------------------------------------------

struct D7D8ScanFilesDomain;

impl MigrationDomain for D7D8ScanFilesDomain {
    fn id(&self) -> &'static str {
        "D7_D8_scan_files"
    }

    fn label(&self) -> &'static str {
        "Scan Runs & Files (scan_runs, files with storage_key and composite membership FK)"
    }

    fn status(&self) -> DomainStatus {
        DomainStatus::Implemented
    }

    fn convert(&self, ctx: &mut ConvertContext<'_>) -> MigrationResult<(u64, Vec<String>)> {
        let stage = MigrationStage::ConvertDomains;
        let mut count = 0u64;

        // 1. scan_runs
        {
            let mut stmt = ctx
                .src
                .prepare(
                    "SELECT id, storage_id, started_at, finished_at, mode, status,
                            files_scanned, files_added, files_updated, files_skipped,
                            files_missing, bytes_hashed, error_count, message
                     FROM scan_runs ORDER BY id ASC",
                )
                .map_err(map_sqlite(stage))?;
            let mut ins = ctx
                .dst
                .prepare(
                    "INSERT INTO scan_runs (
                        id, storage_key, started_at, finished_at, mode, status,
                        files_scanned, files_added, files_updated, files_skipped,
                        files_missing, bytes_hashed, error_count, message
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                )
                .map_err(map_sqlite(stage))?;
            let mut rows = stmt.query([]).map_err(map_sqlite(stage))?;
            while let Some(r) = rows.next().map_err(map_sqlite(stage))? {
                let id: i64 = r.get(0).map_err(map_sqlite(stage))?;
                let id_str = id.to_string();
                let storage_id_opt: Option<String> = r.get(1).map_err(map_sqlite(stage))?;
                let storage_key = match storage_id_opt {
                    None => None,
                    Some(sid) => Some(*ctx.storage_keys.get(&sid).ok_or_else(|| {
                        MigrationError::new(
                            stage,
                            MigrationErrorKind::ConversionFailure {
                                location: RowLocation::new("scan_runs", "storage_id", &id_str),
                                reason: format!("unknown storage_id '{sid}'"),
                            },
                        )
                    })?),
                };
                let started_raw: String = r.get(2).map_err(map_sqlite(stage))?;
                let finished_raw: Option<String> = r.get(3).map_err(map_sqlite(stage))?;
                let started_at = parse_req_ts("scan_runs", "started_at", &id_str, &started_raw)?;
                let finished_at =
                    parse_opt_ts("scan_runs", "finished_at", &id_str, finished_raw.as_deref())?;

                ins.execute(params![
                    id,
                    storage_key,
                    started_at,
                    finished_at,
                    r.get::<_, String>(4).map_err(map_sqlite(stage))?,
                    r.get::<_, String>(5).map_err(map_sqlite(stage))?,
                    r.get::<_, i64>(6).map_err(map_sqlite(stage))?,
                    r.get::<_, i64>(7).map_err(map_sqlite(stage))?,
                    r.get::<_, i64>(8).map_err(map_sqlite(stage))?,
                    r.get::<_, i64>(9).map_err(map_sqlite(stage))?,
                    r.get::<_, i64>(10).map_err(map_sqlite(stage))?,
                    r.get::<_, i64>(11).map_err(map_sqlite(stage))?,
                    r.get::<_, i64>(12).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<String>>(13).map_err(map_sqlite(stage))?,
                ])
                .map_err(map_sqlite(stage))?;
                count += 1;
            }
        }

        // 2. files (preserving NULL asset_id / content_id without inferring from other copies)
        {
            let mut stmt = ctx
                .src
                .prepare(
                    "SELECT id, storage_id, rel_path, file_name, file_stem, ext, byte_size,
                            mtime_ns, ctime_ns, content_id, asset_id, role, presence,
                            last_seen_scan_id, created_at, updated_at, last_seen_at, last_verified_at
                     FROM files ORDER BY id ASC",
                )
                .map_err(map_sqlite(stage))?;
            let mut ins = ctx
                .dst
                .prepare(
                    "INSERT INTO files (
                        id, storage_key, rel_path, file_name, file_stem, ext, byte_size,
                        mtime_ns, ctime_ns, content_id, asset_id, role, presence,
                        last_seen_scan_id, created_at, updated_at, last_seen_at, last_verified_at
                     ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18
                     )",
                )
                .map_err(map_sqlite(stage))?;
            let mut rows = stmt.query([]).map_err(map_sqlite(stage))?;
            while let Some(r) = rows.next().map_err(map_sqlite(stage))? {
                let id: i64 = r.get(0).map_err(map_sqlite(stage))?;
                let id_str = id.to_string();
                let storage_id: String = r.get(1).map_err(map_sqlite(stage))?;
                let storage_key = *ctx.storage_keys.get(&storage_id).ok_or_else(|| {
                    MigrationError::new(
                        stage,
                        MigrationErrorKind::ConversionFailure {
                            location: RowLocation::new("files", "storage_id", &id_str),
                            reason: format!("unknown storage_id '{storage_id}'"),
                        },
                    )
                })?;
                let created_raw: String = r.get(14).map_err(map_sqlite(stage))?;
                let updated_raw: String = r.get(15).map_err(map_sqlite(stage))?;
                let last_seen_raw: Option<String> = r.get(16).map_err(map_sqlite(stage))?;
                let last_verified_raw: Option<String> = r.get(17).map_err(map_sqlite(stage))?;

                let created_at = parse_req_ts("files", "created_at", &id_str, &created_raw)?;
                let updated_at = parse_req_ts("files", "updated_at", &id_str, &updated_raw)?;
                let last_seen_at =
                    parse_opt_ts("files", "last_seen_at", &id_str, last_seen_raw.as_deref())?;
                let last_verified_at = parse_opt_ts(
                    "files",
                    "last_verified_at",
                    &id_str,
                    last_verified_raw.as_deref(),
                )?;

                ins.execute(params![
                    id,
                    storage_key,
                    r.get::<_, String>(2).map_err(map_sqlite(stage))?,
                    r.get::<_, String>(3).map_err(map_sqlite(stage))?,
                    r.get::<_, String>(4).map_err(map_sqlite(stage))?,
                    r.get::<_, String>(5).map_err(map_sqlite(stage))?,
                    r.get::<_, i64>(6).map_err(map_sqlite(stage))?,
                    r.get::<_, i64>(7).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<i64>>(8).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<i64>>(9).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<i64>>(10).map_err(map_sqlite(stage))?,
                    r.get::<_, String>(11).map_err(map_sqlite(stage))?,
                    r.get::<_, String>(12).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<i64>>(13).map_err(map_sqlite(stage))?,
                    created_at,
                    updated_at,
                    last_seen_at,
                    last_verified_at,
                ])
                .map_err(map_sqlite(stage))?;
                count += 1;
            }
        }

        Ok((count, vec![format!("migrated {count} scan_run/file row(s)")]))
    }

    fn verify(&self, ctx: &VerifyContext<'_>) -> MigrationResult<Vec<String>> {
        let stage = MigrationStage::VerifyTarget;
        let src_runs: i64 = ctx
            .src
            .query_row("SELECT COUNT(*) FROM scan_runs", [], |r| r.get(0))
            .map_err(map_sqlite(stage))?;
        let dst_runs: i64 = ctx
            .dst
            .query_row("SELECT COUNT(*) FROM scan_runs", [], |r| r.get(0))
            .map_err(map_sqlite(stage))?;
        let src_files: i64 = ctx
            .src
            .query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0))
            .map_err(map_sqlite(stage))?;
        let dst_files: i64 = ctx
            .dst
            .query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0))
            .map_err(map_sqlite(stage))?;
        if src_runs != dst_runs {
            return Err(verify_err(
                self.id(),
                format!("scan_runs count mismatch: src={src_runs}, dst={dst_runs}"),
            ));
        }
        if src_files != dst_files {
            return Err(verify_err(
                self.id(),
                format!("files count mismatch: src={src_files}, dst={dst_files}"),
            ));
        }
        // Verify NULL asset_id count is preserved identically (no guessing from other copies).
        let src_null_assets: i64 = ctx
            .src
            .query_row("SELECT COUNT(*) FROM files WHERE asset_id IS NULL", [], |r| r.get(0))
            .map_err(map_sqlite(stage))?;
        let dst_null_assets: i64 = ctx
            .dst
            .query_row("SELECT COUNT(*) FROM files WHERE asset_id IS NULL", [], |r| r.get(0))
            .map_err(map_sqlite(stage))?;
        if src_null_assets != dst_null_assets {
            return Err(verify_err(
                self.id(),
                format!("files NULL asset_id count changed: src={src_null_assets}, dst={dst_null_assets}"),
            ));
        }
        Ok(vec![format!("scan_runs={dst_runs}, files={dst_files}")])
    }
}

// ---------------------------------------------------------------------------
// D5 Content Metadata, Chosen Representative, and Legacy Overrides
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq)]
struct ExifRow {
    captured_at: Option<String>,
    captured_subsec: Option<String>,
    captured_offset_minutes: Option<i32>,
    camera_make: Option<String>,
    camera_model: Option<String>,
    camera_serial: Option<String>,
    lens_model_raw: Option<String>,
    lens_model: Option<String>,
    focal_length_mm: Option<f64>,
    focal_length_35mm: Option<f64>,
    f_number: Option<f64>,
    shutter_speed_s: Option<f64>,
    shutter_speed_str: Option<String>,
    iso: Option<i64>,
    exposure_bias: Option<f64>,
    width: Option<i64>,
    height: Option<i64>,
    orientation: Option<i64>,
    gps_lat: Option<f64>,
    gps_lon: Option<f64>,
    duration_ms: Option<i64>,
    fps: Option<f64>,
}

impl ExifRow {
    fn non_null_exif_count(&self) -> usize {
        let mut n = 0usize;
        if self.captured_at.is_some() { n += 1; }
        if self.captured_subsec.is_some() { n += 1; }
        if self.camera_make.is_some() { n += 1; }
        if self.camera_model.is_some() { n += 1; }
        if self.camera_serial.is_some() { n += 1; }
        if self.lens_model_raw.is_some() { n += 1; }
        if self.lens_model.is_some() { n += 1; }
        if self.focal_length_mm.is_some() { n += 1; }
        if self.focal_length_35mm.is_some() { n += 1; }
        if self.f_number.is_some() { n += 1; }
        if self.shutter_speed_s.is_some() { n += 1; }
        if self.shutter_speed_str.is_some() { n += 1; }
        if self.iso.is_some() { n += 1; }
        if self.exposure_bias.is_some() { n += 1; }
        if self.width.is_some() { n += 1; }
        if self.height.is_some() { n += 1; }
        if self.orientation.is_some() { n += 1; }
        if self.gps_lat.is_some() { n += 1; }
        if self.gps_lon.is_some() { n += 1; }
        if self.duration_ms.is_some() { n += 1; }
        if self.fps.is_some() { n += 1; }
        n
    }

    fn get_field(&self, field: MetadataField) -> MetadataValue {
        match field {
            MetadataField::Capture => MetadataValue::Capture(CaptureOverrideValue {
                captured_at: self.captured_at.clone(),
                captured_subsec: self.captured_subsec.clone(),
                captured_offset_minutes: self.captured_offset_minutes,
            }),
            MetadataField::CameraMake => MetadataValue::Text(self.camera_make.clone()),
            MetadataField::CameraModel => MetadataValue::Text(self.camera_model.clone()),
            MetadataField::CameraSerial => MetadataValue::Text(self.camera_serial.clone()),
            MetadataField::LensModelRaw => MetadataValue::Text(self.lens_model_raw.clone()),
            MetadataField::LensModel => MetadataValue::Text(self.lens_model.clone()),
            MetadataField::FocalLengthMm => MetadataValue::Real(self.focal_length_mm),
            MetadataField::FocalLength35mm => MetadataValue::Real(self.focal_length_35mm),
            MetadataField::FNumber => MetadataValue::Real(self.f_number),
            MetadataField::ShutterSpeedS => MetadataValue::Real(self.shutter_speed_s),
            MetadataField::ShutterSpeedStr => MetadataValue::Text(self.shutter_speed_str.clone()),
            MetadataField::Iso => MetadataValue::Integer(self.iso),
            MetadataField::ExposureBias => MetadataValue::Real(self.exposure_bias),
            MetadataField::Width => MetadataValue::Integer(self.width),
            MetadataField::Height => MetadataValue::Integer(self.height),
            MetadataField::Orientation => MetadataValue::Integer(self.orientation),
            MetadataField::GpsLat => MetadataValue::Real(self.gps_lat),
            MetadataField::GpsLon => MetadataValue::Real(self.gps_lon),
            MetadataField::DurationMs => MetadataValue::Integer(self.duration_ms),
            MetadataField::Fps => MetadataValue::Real(self.fps),
        }
    }
}

#[derive(Debug, Clone)]
struct Candidate {
    content_id: i64,
    is_original: bool,
    is_raw: bool,
    hash_algo: String,
    hash_hex: String,
    exif: ExifRow,
}

fn is_raw_format(format: &str) -> bool {
    matches!(
        format.to_ascii_lowercase().as_str(),
        "cr2" | "cr3" | "nef" | "nrw" | "arw" | "srf" | "sr2" | "orf" | "rw2" | "dng" | "raf" | "pef" | "srw"
    )
}

fn is_excluded_sidecar_format(format: &str) -> bool {
    matches!(format.to_ascii_lowercase().as_str(), "thm" | "xmp")
}

fn opt_conflict(a: &Option<String>, b: &Option<String>) -> bool {
    matches!((a, b), (Some(x), Some(y)) if x != y)
}

fn select_representative(candidates: &[Candidate]) -> Option<&Candidate> {
    if candidates.is_empty() {
        return None;
    }
    let has_original = candidates.iter().any(|c| c.is_original);
    let pool: Vec<&Candidate> = candidates
        .iter()
        .filter(|c| !has_original || c.is_original)
        .collect();

    let cmp_base = |a: &&Candidate, b: &&Candidate| -> Ordering {
        let a_valid = a
            .exif
            .captured_at
            .as_deref()
            .is_some_and(is_valid_capture_timestamp);
        let b_valid = b
            .exif
            .captured_at
            .as_deref()
            .is_some_and(is_valid_capture_timestamp);
        b.is_original
            .cmp(&a.is_original)
            .then_with(|| b_valid.cmp(&a_valid))
            .then_with(|| b.is_raw.cmp(&a.is_raw))
            .then_with(|| b.exif.non_null_exif_count().cmp(&a.exif.non_null_exif_count()))
            .then_with(|| a.hash_algo.cmp(&b.hash_algo))
            .then_with(|| a.hash_hex.cmp(&b.hash_hex))
            .then_with(|| a.content_id.cmp(&b.content_id))
    };

    let base = pool.iter().copied().min_by(|a, b| cmp_base(a, b))?;
    if !base.is_original {
        return Some(base);
    }
    let Some(base_cap) = base.exif.captured_at.as_deref().filter(|s| is_valid_capture_timestamp(s)) else {
        return Some(base);
    };

    let refined = pool
        .iter()
        .copied()
        .filter(|c| {
            c.is_original
                && c.exif.captured_at.as_deref() == Some(base_cap)
                && !opt_conflict(&base.exif.captured_subsec, &c.exif.captured_subsec)
                && !opt_conflict(&base.exif.camera_model, &c.exif.camera_model)
                && !opt_conflict(&base.exif.camera_serial, &c.exif.camera_serial)
                && !opt_conflict(&base.exif.lens_model, &c.exif.lens_model)
        })
        .min_by(|a, b| {
            b.exif
                .captured_subsec
                .is_some()
                .cmp(&a.exif.captured_subsec.is_some())
                .then_with(|| {
                    b.exif
                        .captured_offset_minutes
                        .is_some()
                        .cmp(&a.exif.captured_offset_minutes.is_some())
                })
                .then_with(|| b.exif.non_null_exif_count().cmp(&a.exif.non_null_exif_count()))
                .then_with(|| b.is_raw.cmp(&a.is_raw))
                .then_with(|| a.hash_algo.cmp(&b.hash_algo))
                .then_with(|| a.hash_hex.cmp(&b.hash_hex))
                .then_with(|| a.content_id.cmp(&b.content_id))
        });

    refined.or(Some(base))
}

struct D5MetadataDomain;

impl MigrationDomain for D5MetadataDomain {
    fn id(&self) -> &'static str {
        "D5_metadata"
    }

    fn label(&self) -> &'static str {
        "Content Metadata, Representative Selection (chosen) & Legacy Overrides"
    }

    fn status(&self) -> DomainStatus {
        DomainStatus::Implemented
    }

    fn convert(&self, ctx: &mut ConvertContext<'_>) -> MigrationResult<(u64, Vec<String>)> {
        let stage = MigrationStage::ConvertDomains;
        let mut count = 0u64;
        let mut offsets_extracted = 0u64;
        let mut chosen_count = 0u64;
        let mut legacy_override_count = 0u64;

        // 1. content_metadata -> content_metadata (with matching OffsetTimeOriginal extraction)
        {
            let mut stmt = ctx
                .src
                .prepare(
                    "SELECT content_id, extractor, captured_at, captured_subsec,
                            camera_make, camera_model, camera_serial, lens_model_raw, lens_model,
                            focal_length_mm, focal_length_35mm, f_number, shutter_speed_s,
                            shutter_speed_str, iso, exposure_bias, width, height, orientation,
                            gps_lat, gps_lon, duration_ms, fps, raw_json, extracted_at
                     FROM content_metadata ORDER BY content_id ASC",
                )
                .map_err(map_sqlite(stage))?;
            let mut ins = ctx
                .dst
                .prepare(
                    "INSERT INTO content_metadata (
                        content_id, extractor, captured_at, captured_subsec,
                        camera_make, camera_model, camera_serial, lens_model_raw, lens_model,
                        focal_length_mm, focal_length_35mm, f_number, shutter_speed_s,
                        shutter_speed_str, iso, exposure_bias, width, height, orientation,
                        gps_lat, gps_lon, duration_ms, fps, raw_json, extracted_at,
                        captured_offset_minutes
                     ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13,
                        ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26
                     )",
                )
                .map_err(map_sqlite(stage))?;
            let mut rows = stmt.query([]).map_err(map_sqlite(stage))?;
            while let Some(r) = rows.next().map_err(map_sqlite(stage))? {
                let content_id: i64 = r.get(0).map_err(map_sqlite(stage))?;
                let id_str = content_id.to_string();
                let captured_at: Option<String> = r.get(2).map_err(map_sqlite(stage))?;
                let captured_subsec: Option<String> = r.get(3).map_err(map_sqlite(stage))?;
                let raw_json: Option<String> = r.get(23).map_err(map_sqlite(stage))?;
                let extracted_raw: String = r.get(24).map_err(map_sqlite(stage))?;
                let extracted_at =
                    parse_req_ts("content_metadata", "extracted_at", &id_str, &extracted_raw)?;

                let loc = TimeFieldLocation::new("content_metadata", "raw_json", &id_str);
                let offset_minutes = match raw_json.as_deref() {
                    Some(raw_str) => match serde_json::from_str::<serde_json::Value>(raw_str) {
                        Ok(val) => extract_matching_exif_offset(
                            &val,
                            captured_at.as_deref(),
                            captured_subsec.as_deref(),
                            &loc,
                        )
                        .map_err(|e| {
                            MigrationError::new(
                                stage,
                                MigrationErrorKind::ConversionFailure {
                                    location: RowLocation::new(
                                        "content_metadata",
                                        "raw_json",
                                        &id_str,
                                    ),
                                    reason: e.to_string(),
                                },
                            )
                        })?,
                        Err(e) => {
                            return Err(MigrationError::new(
                                stage,
                                MigrationErrorKind::ConversionFailure {
                                    location: RowLocation::new(
                                        "content_metadata",
                                        "raw_json",
                                        &id_str,
                                    ),
                                    reason: format!("invalid JSON in raw_json: {e}"),
                                },
                            ));
                        }
                    },
                    None => None,
                };
                if offset_minutes.is_some() {
                    offsets_extracted += 1;
                }

                ins.execute(params![
                    content_id,
                    r.get::<_, String>(1).map_err(map_sqlite(stage))?,
                    captured_at,
                    captured_subsec,
                    r.get::<_, Option<String>>(4).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<String>>(5).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<String>>(6).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<String>>(7).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<String>>(8).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<f64>>(9).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<f64>>(10).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<f64>>(11).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<f64>>(12).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<String>>(13).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<i64>>(14).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<f64>>(15).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<i64>>(16).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<i64>>(17).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<i64>>(18).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<f64>>(19).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<f64>>(20).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<i64>>(21).map_err(map_sqlite(stage))?,
                    r.get::<_, Option<f64>>(22).map_err(map_sqlite(stage))?,
                    raw_json,
                    extracted_at,
                    offset_minutes,
                ])
                .map_err(map_sqlite(stage))?;
                count += 1;
            }
        }

        // 2. For each asset in dst, select chosen representative, apply matching captured_offset_minutes,
        //    and record `legacy` overrides for any differing field (including explicit NULL).
        let asset_ids: Vec<(i64, i64, ExifRow)> = {
            let mut stmt = ctx
                .dst
                .prepare(
                    "SELECT id, updated_at, captured_at, captured_subsec, captured_offset_minutes,
                            camera_make, camera_model, camera_serial, lens_model_raw, lens_model,
                            focal_length_mm, focal_length_35mm, f_number, shutter_speed_s,
                            shutter_speed_str, iso, exposure_bias, width, height, orientation,
                            gps_lat, gps_lon, duration_ms, fps
                     FROM assets ORDER BY id ASC",
                )
                .map_err(map_sqlite(stage))?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        ExifRow {
                            captured_at: r.get(2)?,
                            captured_subsec: r.get(3)?,
                            captured_offset_minutes: r.get(4)?,
                            camera_make: r.get(5)?,
                            camera_model: r.get(6)?,
                            camera_serial: r.get(7)?,
                            lens_model_raw: r.get(8)?,
                            lens_model: r.get(9)?,
                            focal_length_mm: r.get(10)?,
                            focal_length_35mm: r.get(11)?,
                            f_number: r.get(12)?,
                            shutter_speed_s: r.get(13)?,
                            shutter_speed_str: r.get(14)?,
                            iso: r.get(15)?,
                            exposure_bias: r.get(16)?,
                            width: r.get(17)?,
                            height: r.get(18)?,
                            orientation: r.get(19)?,
                            gps_lat: r.get(20)?,
                            gps_lon: r.get(21)?,
                            duration_ms: r.get(22)?,
                            fps: r.get(23)?,
                        },
                    ))
                })
                .map_err(map_sqlite(stage))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(map_sqlite(stage))?
        };

        let mut cand_stmt = ctx
            .dst
            .prepare(
                "SELECT ac.content_id, c.hash_algo, c.hash_hex, c.format,
                        EXISTS(SELECT 1 FROM files f WHERE f.asset_id = ac.asset_id AND f.content_id = ac.content_id AND f.role = 'original') AS has_orig,
                        EXISTS(SELECT 1 FROM files f WHERE f.asset_id = ac.asset_id AND f.content_id = ac.content_id AND f.role = 'exported') AS has_exp,
                        cm.captured_at, cm.captured_subsec, cm.captured_offset_minutes,
                        cm.camera_make, cm.camera_model, cm.camera_serial, cm.lens_model_raw, cm.lens_model,
                        cm.focal_length_mm, cm.focal_length_35mm, cm.f_number, cm.shutter_speed_s,
                        cm.shutter_speed_str, cm.iso, cm.exposure_bias, cm.width, cm.height, cm.orientation,
                        cm.gps_lat, cm.gps_lon, cm.duration_ms, cm.fps
                 FROM asset_contents ac
                 JOIN contents c ON c.id = ac.content_id
                 JOIN content_metadata cm ON cm.content_id = ac.content_id
                 WHERE ac.asset_id = ?1",
            )
            .map_err(map_sqlite(stage))?;

        let mut ins_chosen = ctx
            .dst
            .prepare("INSERT INTO chosen (asset_id, content_id) VALUES (?1, ?2)")
            .map_err(map_sqlite(stage))?;
        let mut ins_override = ctx
            .dst
            .prepare(
                "INSERT INTO metadata_overrides (asset_id, field, origin, value_json, updated_at)
                 VALUES (?1, ?2, 'legacy', ?3, ?4)",
            )
            .map_err(map_sqlite(stage))?;
        let mut upd_offset = ctx
            .dst
            .prepare("UPDATE assets SET captured_offset_minutes = ?2 WHERE id = ?1")
            .map_err(map_sqlite(stage))?;

        for (asset_id, asset_updated_at, v10_exif) in asset_ids {
            let mut candidates = Vec::new();
            {
                let mut rows = cand_stmt.query(params![asset_id]).map_err(map_sqlite(stage))?;
                while let Some(r) = rows.next().map_err(map_sqlite(stage))? {
                    let format: String = r.get(3).map_err(map_sqlite(stage))?;
                    if is_excluded_sidecar_format(&format) {
                        continue;
                    }
                    let has_orig: bool = r.get(4).map_err(map_sqlite(stage))?;
                    let has_exp: bool = r.get(5).map_err(map_sqlite(stage))?;
                    if !has_orig && !has_exp {
                        continue;
                    }
                    candidates.push(Candidate {
                        content_id: r.get(0).map_err(map_sqlite(stage))?,
                        hash_algo: r.get(1).map_err(map_sqlite(stage))?,
                        hash_hex: r.get(2).map_err(map_sqlite(stage))?,
                        is_raw: is_raw_format(&format),
                        is_original: has_orig,
                        exif: ExifRow {
                            captured_at: r.get(6).map_err(map_sqlite(stage))?,
                            captured_subsec: r.get(7).map_err(map_sqlite(stage))?,
                            captured_offset_minutes: r.get(8).map_err(map_sqlite(stage))?,
                            camera_make: r.get(9).map_err(map_sqlite(stage))?,
                            camera_model: r.get(10).map_err(map_sqlite(stage))?,
                            camera_serial: r.get(11).map_err(map_sqlite(stage))?,
                            lens_model_raw: r.get(12).map_err(map_sqlite(stage))?,
                            lens_model: r.get(13).map_err(map_sqlite(stage))?,
                            focal_length_mm: r.get(14).map_err(map_sqlite(stage))?,
                            focal_length_35mm: r.get(15).map_err(map_sqlite(stage))?,
                            f_number: r.get(16).map_err(map_sqlite(stage))?,
                            shutter_speed_s: r.get(17).map_err(map_sqlite(stage))?,
                            shutter_speed_str: r.get(18).map_err(map_sqlite(stage))?,
                            iso: r.get(19).map_err(map_sqlite(stage))?,
                            exposure_bias: r.get(20).map_err(map_sqlite(stage))?,
                            width: r.get(21).map_err(map_sqlite(stage))?,
                            height: r.get(22).map_err(map_sqlite(stage))?,
                            orientation: r.get(23).map_err(map_sqlite(stage))?,
                            gps_lat: r.get(24).map_err(map_sqlite(stage))?,
                            gps_lon: r.get(25).map_err(map_sqlite(stage))?,
                            duration_ms: r.get(26).map_err(map_sqlite(stage))?,
                            fps: r.get(27).map_err(map_sqlite(stage))?,
                        },
                    });
                }
            }

            let Some(winner) = select_representative(&candidates) else {
                continue;
            };

            ins_chosen
                .execute(params![asset_id, winner.content_id])
                .map_err(map_sqlite(stage))?;
            chosen_count += 1;

            let row_label = format!("asset#{asset_id}");
            for field in MetadataField::ALL {
                if field == MetadataField::Capture {
                    if v10_exif.captured_at == winner.exif.captured_at
                        && v10_exif.captured_subsec == winner.exif.captured_subsec
                    {
                        if let Some(off) = winner.exif.captured_offset_minutes {
                            upd_offset
                                .execute(params![asset_id, off])
                                .map_err(map_sqlite(stage))?;
                        }
                    } else {
                        let legacy_val = v10_exif.get_field(MetadataField::Capture);
                        let value_json = legacy_val
                            .validate_and_to_json(MetadataField::Capture, &row_label)
                            .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Db(e)))?;
                        ins_override
                            .execute(params![
                                asset_id,
                                MetadataField::Capture.as_str(),
                                value_json,
                                asset_updated_at
                            ])
                            .map_err(map_sqlite(stage))?;
                        legacy_override_count += 1;
                    }
                    continue;
                }

                let old_val = v10_exif.get_field(field);
                let chosen_val = winner.exif.get_field(field);
                if old_val != chosen_val {
                    let value_json = old_val
                        .validate_and_to_json(field, &row_label)
                        .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Db(e)))?;
                    ins_override
                        .execute(params![asset_id, field.as_str(), value_json, asset_updated_at])
                        .map_err(map_sqlite(stage))?;
                    legacy_override_count += 1;
                }
            }
        }

        Ok((
            count,
            vec![format!(
                "content_metadata={count}, offsets_extracted={offsets_extracted}, chosen={chosen_count}, legacy_overrides={legacy_override_count}"
            )],
        ))
    }

    fn verify(&self, ctx: &VerifyContext<'_>) -> MigrationResult<Vec<String>> {
        let stage = MigrationStage::VerifyTarget;
        let src_cm: i64 = ctx
            .src
            .query_row("SELECT COUNT(*) FROM content_metadata", [], |r| r.get(0))
            .map_err(map_sqlite(stage))?;
        let dst_cm: i64 = ctx
            .dst
            .query_row("SELECT COUNT(*) FROM content_metadata", [], |r| r.get(0))
            .map_err(map_sqlite(stage))?;
        if src_cm != dst_cm {
            return Err(verify_err(
                self.id(),
                format!("content_metadata count mismatch: src={src_cm}, dst={dst_cm}"),
            ));
        }
        let chosen: i64 = ctx
            .dst
            .query_row("SELECT COUNT(*) FROM chosen", [], |r| r.get(0))
            .map_err(map_sqlite(stage))?;
        let overrides: i64 = ctx
            .dst
            .query_row("SELECT COUNT(*) FROM metadata_overrides WHERE origin = 'legacy'", [], |r| r.get(0))
            .map_err(map_sqlite(stage))?;
        Ok(vec![format!(
            "content_metadata={dst_cm}, chosen={chosen}, legacy_overrides={overrides}"
        )])
    }
}

// ---------------------------------------------------------------------------
// D6 Summary Cache & Curation
// ---------------------------------------------------------------------------

struct D6CurationCacheDomain;

impl MigrationDomain for D6CurationCacheDomain {
    fn id(&self) -> &'static str {
        "D6_curation_cache"
    }

    fn label(&self) -> &'static str {
        "Summary Cache Discard & Asset Curation Preservation"
    }

    fn status(&self) -> DomainStatus {
        DomainStatus::Implemented
    }

    fn convert(&self, _ctx: &mut ConvertContext<'_>) -> MigrationResult<(u64, Vec<String>)> {
        // summary_cache is deliberately discarded on migration per docs/schema-v11.md.
        Ok((
            0,
            vec!["summary_cache discarded (regenerated on demand in v11)".to_string()],
        ))
    }

    fn verify(&self, ctx: &VerifyContext<'_>) -> MigrationResult<Vec<String>> {
        let stage = MigrationStage::VerifyTarget;
        let cache_rows: i64 = ctx
            .dst
            .query_row("SELECT COUNT(*) FROM summary_cache", [], |r| r.get(0))
            .map_err(map_sqlite(stage))?;
        if cache_rows != 0 {
            return Err(verify_err(
                self.id(),
                format!("expected empty summary_cache after migration, found {cache_rows}"),
            ));
        }

        // Verify curation columns (rating, pick_status, is_favorite, hot_pinned) match 1:1.
        let src_curation: Vec<(i64, i64, String, i64, i64)> = ctx
            .src
            .prepare("SELECT id, rating, pick_status, is_favorite, hot_pinned FROM assets ORDER BY id ASC")
            .map_err(map_sqlite(stage))?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .map_err(map_sqlite(stage))?
            .collect::<Result<_, _>>()
            .map_err(map_sqlite(stage))?;
        let dst_curation: Vec<(i64, i64, String, i64, i64)> = ctx
            .dst
            .prepare("SELECT id, rating, pick_status, is_favorite, hot_pinned FROM assets ORDER BY id ASC")
            .map_err(map_sqlite(stage))?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .map_err(map_sqlite(stage))?
            .collect::<Result<_, _>>()
            .map_err(map_sqlite(stage))?;
        if src_curation != dst_curation {
            return Err(verify_err(
                self.id(),
                "asset curation columns (rating/pick_status/is_favorite/hot_pinned) mismatch",
            ));
        }
        Ok(vec![format!(
            "summary_cache=0, curation_verified={}",
            dst_curation.len()
        )])
    }
}

// ---------------------------------------------------------------------------
// D10a Journal History & Pending
// ---------------------------------------------------------------------------

struct D10aJournalDomain;

impl MigrationDomain for D10aJournalDomain {
    fn id(&self) -> &'static str {
        "D10a_journal"
    }

    fn label(&self) -> &'static str {
        "Operation Journal (operation_journal -> journal_history + journal_pending)"
    }

    fn status(&self) -> DomainStatus {
        DomainStatus::Implemented
    }

    fn convert(&self, ctx: &mut ConvertContext<'_>) -> MigrationResult<(u64, Vec<String>)> {
        let stage = MigrationStage::ConvertDomains;
        let mut count = 0u64;
        let mut stmt = ctx
            .src
            .prepare(
                "SELECT id, op_group_id, op_type, state, host_id, asset_id, file_id,
                        src_storage_id, src_rel_path, dst_storage_id, dst_rel_path,
                        expected_algo, expected_hash, actual_hash, byte_size, error_message,
                        created_at, updated_at
                 FROM operation_journal ORDER BY id ASC",
            )
            .map_err(map_sqlite(stage))?;
        let mut ins = ctx
            .dst
            .prepare(
                "INSERT INTO journal_history (
                    id, op_group_id, op_type, state, host_id, asset_id, file_id,
                    src_storage_id, src_rel_path, dst_storage_id, dst_rel_path,
                    expected_algo, expected_hash, actual_hash, byte_size, error_message,
                    created_at, updated_at
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18
                 )",
            )
            .map_err(map_sqlite(stage))?;

        let mut rows = stmt.query([]).map_err(map_sqlite(stage))?;
        while let Some(r) = rows.next().map_err(map_sqlite(stage))? {
            let id: i64 = r.get(0).map_err(map_sqlite(stage))?;
            let id_str = id.to_string();
            let created_raw: String = r.get(16).map_err(map_sqlite(stage))?;
            let updated_raw: String = r.get(17).map_err(map_sqlite(stage))?;
            let created_at = parse_req_ts("operation_journal", "created_at", &id_str, &created_raw)?;
            let updated_at = parse_req_ts("operation_journal", "updated_at", &id_str, &updated_raw)?;

            ins.execute(params![
                id,
                r.get::<_, String>(1).map_err(map_sqlite(stage))?,
                r.get::<_, String>(2).map_err(map_sqlite(stage))?,
                r.get::<_, String>(3).map_err(map_sqlite(stage))?,
                r.get::<_, Option<String>>(4).map_err(map_sqlite(stage))?,
                r.get::<_, Option<i64>>(5).map_err(map_sqlite(stage))?,
                r.get::<_, Option<i64>>(6).map_err(map_sqlite(stage))?,
                r.get::<_, Option<String>>(7).map_err(map_sqlite(stage))?,
                r.get::<_, Option<String>>(8).map_err(map_sqlite(stage))?,
                r.get::<_, Option<String>>(9).map_err(map_sqlite(stage))?,
                r.get::<_, Option<String>>(10).map_err(map_sqlite(stage))?,
                r.get::<_, Option<String>>(11).map_err(map_sqlite(stage))?,
                r.get::<_, Option<String>>(12).map_err(map_sqlite(stage))?,
                r.get::<_, Option<String>>(13).map_err(map_sqlite(stage))?,
                r.get::<_, Option<i64>>(14).map_err(map_sqlite(stage))?,
                r.get::<_, Option<String>>(15).map_err(map_sqlite(stage))?,
                created_at,
                updated_at,
            ])
            .map_err(map_sqlite(stage))?;
            count += 1;
        }

        Ok((count, vec![format!("journal_history={count}, journal_pending=0")]))
    }

    fn verify(&self, ctx: &VerifyContext<'_>) -> MigrationResult<Vec<String>> {
        let stage = MigrationStage::VerifyTarget;
        let src_cnt: i64 = ctx
            .src
            .query_row("SELECT COUNT(*) FROM operation_journal", [], |r| r.get(0))
            .map_err(map_sqlite(stage))?;
        let dst_cnt: i64 = ctx
            .dst
            .query_row("SELECT COUNT(*) FROM journal_history", [], |r| r.get(0))
            .map_err(map_sqlite(stage))?;
        let pending_cnt: i64 = ctx
            .dst
            .query_row("SELECT COUNT(*) FROM journal_pending", [], |r| r.get(0))
            .map_err(map_sqlite(stage))?;
        if src_cnt != dst_cnt {
            return Err(verify_err(
                self.id(),
                format!("journal_history count mismatch: src={src_cnt}, dst={dst_cnt}"),
            ));
        }
        if pending_cnt != 0 {
            return Err(verify_err(
                self.id(),
                format!("expected 0 journal_pending rows, found {pending_cnt}"),
            ));
        }

        // Verify timestamp round-trip on journal_history.
        let mut src_ts = ctx
            .src
            .prepare("SELECT id, created_at, updated_at FROM operation_journal ORDER BY id ASC")
            .map_err(map_sqlite(stage))?;
        let mut dst_ts = ctx
            .dst
            .prepare("SELECT id, created_at, updated_at FROM journal_history ORDER BY id ASC")
            .map_err(map_sqlite(stage))?;
        let src_rows: Vec<(i64, String, String)> = src_ts
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(map_sqlite(stage))?
            .collect::<Result<_, _>>()
            .map_err(map_sqlite(stage))?;
        let dst_rows: Vec<(i64, String, String)> = dst_ts
            .query_map([], |r| {
                let id: i64 = r.get(0)?;
                let c: i64 = r.get(1)?;
                let u: i64 = r.get(2)?;
                Ok((id, format_utc_ns(c), format_utc_ns(u)))
            })
            .map_err(map_sqlite(stage))?
            .collect::<Result<_, _>>()
            .map_err(map_sqlite(stage))?;
        if src_rows != dst_rows {
            return Err(verify_err(
                self.id(),
                "journal_history timestamp round-trip mismatch",
            ));
        }

        Ok(vec![format!("journal_history={dst_cnt}, journal_pending=0")])
    }
}

// ---------------------------------------------------------------------------
// D2 Sequences (AUTOINCREMENT high-water marks)
// ---------------------------------------------------------------------------

const SEQUENCE_MAPPING: &[(&str, &str)] = &[
    ("assets", "assets"),
    ("contents", "contents"),
    ("scan_runs", "scan_runs"),
    ("files", "files"),
    ("operation_journal", "journal_history"),
];

struct D2SequenceDomain;

impl MigrationDomain for D2SequenceDomain {
    fn id(&self) -> &'static str {
        "D2_sequences"
    }

    fn label(&self) -> &'static str {
        "AUTOINCREMENT High-Water Marks (sqlite_sequence preservation)"
    }

    fn status(&self) -> DomainStatus {
        DomainStatus::Implemented
    }

    fn convert(&self, ctx: &mut ConvertContext<'_>) -> MigrationResult<(u64, Vec<String>)> {
        let stage = MigrationStage::ConvertDomains;
        let mut updated = 0u64;

        for (src_table, dst_table) in SEQUENCE_MAPPING {
            let src_seq = read_sqlite_sequence_opt(ctx.src, src_table, stage)?;
            let dst_max: i64 = ctx
                .dst
                .query_row(
                    &format!("SELECT COALESCE(MAX(id), 0) FROM \"{dst_table}\""),
                    [],
                    |r| r.get(0),
                )
                .map_err(map_sqlite(stage))?;

            let target_seq = src_seq.unwrap_or(0).max(dst_max);
            if target_seq > 0 {
                let exists: bool = ctx
                    .dst
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM sqlite_sequence WHERE name = ?1)",
                        params![dst_table],
                        |r| r.get(0),
                    )
                    .map_err(map_sqlite(stage))?;
                if exists {
                    ctx.dst
                        .execute(
                            "UPDATE sqlite_sequence SET seq = ?2 WHERE name = ?1",
                            params![dst_table, target_seq],
                        )
                        .map_err(map_sqlite(stage))?;
                } else {
                    ctx.dst
                        .execute(
                            "INSERT INTO sqlite_sequence (name, seq) VALUES (?1, ?2)",
                            params![dst_table, target_seq],
                        )
                        .map_err(map_sqlite(stage))?;
                }
                updated += 1;
            }
        }

        Ok((
            updated,
            vec![format!("preserved {updated} AUTOINCREMENT high-water mark(s)")],
        ))
    }

    fn verify(&self, ctx: &VerifyContext<'_>) -> MigrationResult<Vec<String>> {
        let stage = MigrationStage::VerifyTarget;
        for (src_table, dst_table) in SEQUENCE_MAPPING {
            let src_seq = read_sqlite_sequence_opt(ctx.src, src_table, stage)?.unwrap_or(0);
            let dst_max: i64 = ctx
                .dst
                .query_row(
                    &format!("SELECT COALESCE(MAX(id), 0) FROM \"{dst_table}\""),
                    [],
                    |r| r.get(0),
                )
                .map_err(map_sqlite(stage))?;
            let expected_min = src_seq.max(dst_max);
            if expected_min > 0 {
                let dst_seq: i64 = ctx
                    .dst
                    .query_row(
                        "SELECT seq FROM sqlite_sequence WHERE name = ?1",
                        params![dst_table],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(map_sqlite(stage))?
                    .unwrap_or(0);
                if dst_seq < expected_min {
                    return Err(verify_err(
                        self.id(),
                        format!(
                            "sqlite_sequence for '{dst_table}' is {dst_seq}, below required high-water mark {expected_min}"
                        ),
                    ));
                }
            }
        }
        Ok(vec!["all AUTOINCREMENT high-water marks >= max(src_seq, dst_max)".to_string()])
    }
}

// ---------------------------------------------------------------------------
// D10b Recover Gate (Pending #72)
// ---------------------------------------------------------------------------

struct D10bRecoverGateDomain;

impl MigrationDomain for D10bRecoverGateDomain {
    fn id(&self) -> &'static str {
        "D10b_recover"
    }

    fn label(&self) -> &'static str {
        "Interrupted Operation Recovery Integration"
    }

    fn status(&self) -> DomainStatus {
        DomainStatus::PendingGate {
            issue: "#72 / #74".to_string(),
            reason: "D10b recover integration is pending; unfinished operations are rejected at ValidateSource".to_string(),
        }
    }

    fn convert(&self, _ctx: &mut ConvertContext<'_>) -> MigrationResult<(u64, Vec<String>)> {
        Ok((0, vec!["unfinished operations gated at ValidateSource".to_string()]))
    }

    fn verify(&self, _ctx: &VerifyContext<'_>) -> MigrationResult<Vec<String>> {
        Ok(vec!["D10b pending gate acknowledged".to_string()])
    }
}
