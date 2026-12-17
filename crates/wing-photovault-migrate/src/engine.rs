//! Core 7-stage v10 -> v11 migration engine with fault hooks, progress reporting,
//! strict source preservation, and atomic exclusive output publishing.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::PathBuf;

use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use wing_photovault_db::v11::{V11Database, SCHEMA_V11_SQL};

use crate::domains::{
    default_domains, ConvertContext, DomainReport, DomainStatus, MigrationDomain, VerifyContext,
};
use crate::error::{
    MigrationError, MigrationErrorKind, MigrationResult, MigrationStage, ProgressEvent,
};
use crate::output::{
    check_free_space, publish_exclusive, validate_output_path_unused, FileIdentity,
};
use crate::snapshot::{
    capture_source_snapshot, fingerprint_source, open_immutable_read_only, verify_source_unchanged,
    SourceFingerprint,
};
use crate::v10::validate_v10_source;

/// Configuration for a standalone v10 -> v11 migration run.
#[derive(Debug, Clone)]
pub struct MigrationOptions {
    pub src_path: PathBuf,
    pub dst_path: PathBuf,
    pub dry_run: bool,
    pub min_free_bytes: u64,
    /// Confirmed source -> final target Asset ids. Never infer merges.
    pub merges: Vec<(i64, i64)>,
}

impl MigrationOptions {
    pub fn new(src_path: impl Into<PathBuf>, dst_path: impl Into<PathBuf>) -> Self {
        Self {
            src_path: src_path.into(),
            dst_path: dst_path.into(),
            dry_run: false,
            min_free_bytes: 0,
            merges: Vec::new(),
        }
    }
}

/// Callback invoked right before each migration stage (used for deterministic fault injection).
pub type BeforeStageHook = Box<dyn FnMut(MigrationStage) -> Result<(), String>>;

/// Callback invoked for structured progress updates.
pub type ProgressCallback = Box<dyn FnMut(ProgressEvent)>;

/// Optional progress callback and deterministic test/fault-injection hooks.
#[derive(Default)]
pub struct MigrationHooks {
    pub available_bytes_override: Option<u64>,
    pub target_max_page_count: Option<u32>,
    pub before_stage: Option<BeforeStageHook>,
    pub progress: Option<ProgressCallback>,
}

/// Structured result of a completed migration (or dry-run).
#[derive(Debug, Clone, Serialize)]
pub struct MigrationReport {
    pub src_path: PathBuf,
    pub dst_path: PathBuf,
    pub dry_run: bool,
    pub output_published: bool,
    /// Conversion alone never authorizes switching. Use wingpv-cutover prepare.
    pub switch_eligible: bool,
    pub switch_eligibility_reason: String,
    pub source_fingerprint: SourceFingerprint,
    pub wal_frames_applied: u64,
    pub output_bytes: Option<u64>,
    pub output_blake3: Option<String>,
    pub domains: Vec<DomainReport>,
    pub progress_log: Vec<ProgressEvent>,
}

fn emit_progress(
    log: &mut Vec<ProgressEvent>,
    hooks: &mut MigrationHooks,
    stage: MigrationStage,
    message: impl Into<String>,
    rows_processed: Option<u64>,
    rows_total: Option<u64>,
) {
    let ev = ProgressEvent {
        stage,
        step_index: stage.step_index(),
        total_steps: MigrationStage::ALL.len(),
        message: message.into(),
        rows_processed,
        rows_total,
    };
    log.push(ev.clone());
    if let Some(cb) = hooks.progress.as_mut() {
        cb(ev);
    }
}

fn run_hook(stage: MigrationStage, hooks: &mut MigrationHooks) -> MigrationResult<()> {
    if let Some(cb) = hooks.before_stage.as_mut() {
        if let Err(reason) = cb(stage) {
            return Err(MigrationError::new(
                stage,
                MigrationErrorKind::InjectedFault { stage, reason },
            ));
        }
    }
    Ok(())
}

fn hash_open_file_blake3(f: &mut File, stage: MigrationStage) -> MigrationResult<(u64, String)> {
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Io(e)))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((total, hasher.finalize().to_hex().to_string()))
}

/// Run the standalone v10 -> v11 migration using the default D11a domain registry.
pub fn migrate_v10_to_v11(
    options: &MigrationOptions,
    hooks: &mut MigrationHooks,
) -> MigrationResult<MigrationReport> {
    let domains = default_domains();
    migrate_with_domains(options, hooks, &domains)
}

/// Run the standalone v10 -> v11 migration with an explicit ordered list of domains.
///
/// Allows D9, D10b, and D11b PRs (and tests) to plug in additional converters and verifiers
/// without modifying the core snapshot/publish engine.
pub fn migrate_with_domains(
    options: &MigrationOptions,
    hooks: &mut MigrationHooks,
    domains: &[Box<dyn MigrationDomain>],
) -> MigrationResult<MigrationReport> {
    let mut progress_log = Vec::new();
    let result = migrate_inner(options, hooks, domains, &mut progress_log);
    result.map_err(|err| err.with_progress(progress_log))
}

fn migrate_inner(
    options: &MigrationOptions,
    hooks: &mut MigrationHooks,
    domains: &[Box<dyn MigrationDomain>],
    progress_log: &mut Vec<ProgressEvent>,
) -> MigrationResult<MigrationReport> {
    // -----------------------------------------------------------------------
    // Stage 1: PreflightPaths (paths, same-entity alias, existing output, free space)
    // -----------------------------------------------------------------------
    let stage = MigrationStage::PreflightPaths;
    run_hook(stage, hooks)?;
    emit_progress(
        progress_log,
        hooks,
        stage,
        "checking source/output paths, aliases, sidecars, and available disk space",
        None,
        None,
    );

    let out_parent = validate_output_path_unused(&options.src_path, &options.dst_path, stage)?;
    let preflight_fp = fingerprint_source(&options.src_path, stage)?;
    let _available = check_free_space(
        &out_parent,
        preflight_fp.total_source_bytes(),
        options.min_free_bytes,
        hooks.available_bytes_override,
        stage,
    )?;

    // Allocate private staging directory on the SAME volume as `dst_path` so atomic
    // `hard_link` publish works and cleanup never touches `dst_path` or competitors.
    let staging_dir = tempfile::Builder::new()
        .prefix(".wingpv-migrate-")
        .tempdir_in(&out_parent)
        .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Io(e)))?;

    // -----------------------------------------------------------------------
    // Stage 2: SnapshotSource (private read-only copy + WAL integrity & folding)
    // -----------------------------------------------------------------------
    let stage = MigrationStage::SnapshotSource;
    run_hook(stage, hooks)?;
    emit_progress(
        progress_log,
        hooks,
        stage,
        "capturing consistent private snapshot without mutating source",
        None,
        None,
    );

    let captured = capture_source_snapshot(&options.src_path, staging_dir.path())?;
    if captured.source_fingerprint != preflight_fp {
        return Err(MigrationError::new(
            stage,
            MigrationErrorKind::SourceMutated(
                "source database changed between preflight and snapshot capture".to_string(),
            ),
        ));
    }

    // -----------------------------------------------------------------------
    // Stage 3: ValidateSource (strict canonical v10 generation, integrity, FK, journal gate)
    // -----------------------------------------------------------------------
    let stage = MigrationStage::ValidateSource;
    run_hook(stage, hooks)?;
    emit_progress(
        progress_log,
        hooks,
        stage,
        "validating canonical Schema v10 generation, integrity, foreign keys, and journal",
        None,
        None,
    );

    let src_conn = open_immutable_read_only(&captured.snapshot_path, stage)?;
    validate_v10_source(&src_conn)?;

    // -----------------------------------------------------------------------
    // Stage 4: InitializeTarget (create staging v11 DB from canonical SCHEMA_V11_SQL)
    // -----------------------------------------------------------------------
    let stage = MigrationStage::InitializeTarget;
    run_hook(stage, hooks)?;
    emit_progress(
        progress_log,
        hooks,
        stage,
        "initializing private Schema v11 staging database",
        None,
        None,
    );

    let staging_db_path = staging_dir.path().join("target_v11.db");
    let dst_conn = Connection::open_with_flags(
        &staging_db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Sqlite(e)))?;

    dst_conn
        .execute_batch("PRAGMA foreign_keys = ON; PRAGMA synchronous = FULL;")
        .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Sqlite(e)))?;
    dst_conn
        .execute_batch(SCHEMA_V11_SQL)
        .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Sqlite(e)))?;

    if let Some(max_pages) = hooks.target_max_page_count {
        dst_conn
            .execute_batch(&format!("PRAGMA main.max_page_count = {max_pages};"))
            .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Sqlite(e)))?;
    }

    // -----------------------------------------------------------------------
    // Stage 5: ConvertDomains (transactional per-domain conversion)
    // -----------------------------------------------------------------------
    let stage = MigrationStage::ConvertDomains;
    run_hook(stage, hooks)?;
    emit_progress(
        progress_log,
        hooks,
        stage,
        "converting v10 tables into Schema v11 domains",
        Some(0),
        Some(domains.len() as u64),
    );

    let mut ctx = ConvertContext {
        src: &src_conn,
        dst: &dst_conn,
        storage_keys: BTreeMap::new(),
        dry_run: options.dry_run,
    };

    dst_conn
        .execute_batch("BEGIN IMMEDIATE;")
        .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Sqlite(e)))?;

    let mut domain_reports: Vec<DomainReport> = Vec::with_capacity(domains.len());
    for (idx, domain) in domains.iter().enumerate() {
        let (rows_converted, notes) = match domain.convert(&mut ctx) {
            Ok(res) => res,
            Err(err) => {
                let _ = dst_conn.execute_batch("ROLLBACK;");
                return Err(err);
            }
        };
        domain_reports.push(DomainReport {
            id: domain.id().to_string(),
            label: domain.label().to_string(),
            status: domain.status(),
            rows_converted,
            verified: false,
            notes,
        });
        emit_progress(
            progress_log,
            hooks,
            stage,
            format!("converted domain {} ({rows_converted} row(s))", domain.id()),
            Some((idx + 1) as u64),
            Some(domains.len() as u64),
        );
    }

    dst_conn
        .execute_batch("COMMIT;")
        .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Sqlite(e)))?;

    // -----------------------------------------------------------------------
    // Stage 6: VerifyTarget (domain verifiers + product V11Database validation)
    // -----------------------------------------------------------------------
    let stage = MigrationStage::VerifyTarget;
    run_hook(stage, hooks)?;
    emit_progress(
        progress_log,
        hooks,
        stage,
        "verifying Schema v11 output across all domains and product V11Database guard",
        Some(0),
        Some(domains.len() as u64),
    );

    {
        let verify_ctx = VerifyContext {
            src: &src_conn,
            dst: &dst_conn,
            storage_keys: &ctx.storage_keys,
        };
        for (idx, domain) in domains.iter().enumerate() {
            let vnotes = domain.verify(&verify_ctx)?;
            domain_reports[idx].verified = true;
            domain_reports[idx].notes.extend(vnotes);
            emit_progress(
                progress_log,
                hooks,
                stage,
                format!("verified domain {}", domain.id()),
                Some((idx + 1) as u64),
                Some(domains.len() as u64),
            );
        }
    }

    // Apply only explicitly confirmed D4 merges inside private staging.
    // Flat plans avoid a clock-dependent intermediate snapshot in asset_redirects.
    if !options.merges.is_empty() {
        for &(from, to) in &options.merges {
            if options.merges.iter().any(|&(source, _)| source == to) {
                return Err(MigrationError::new(stage, MigrationErrorKind::VerificationFailure {
                    domain: "asset_redirects".into(),
                    reason: format!("merge {from}:{to} must point directly to the final Asset"),
                }));
            }
            V11Database::merge_staged_assets(&dst_conn, from, to)
                .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Db(e)))?;
        }
    }

    // Close staging DB cleanly and ensure standalone format before product V11Database validation.
    dst_conn
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode = DELETE;")
        .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Sqlite(e)))?;
    dst_conn
        .close()
        .map_err(|(_, e)| MigrationError::new(stage, MigrationErrorKind::Sqlite(e)))?;
    drop(src_conn);

    // Validate the staging v11 DB through the real product `V11Database` guard & queries.
    V11Database::validate_candidate(&staging_db_path)
        .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Db(e)))?;
    {
        let v11 = V11Database::open_snapshot_read_only(&staging_db_path)
            .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Db(e)))?;
        let integrity = v11
            .integrity_check()
            .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Db(e)))?;
        if !integrity.is_empty() {
            return Err(MigrationError::new(
                stage,
                MigrationErrorKind::VerificationFailure {
                    domain: "V11Database".to_string(),
                    reason: format!("v11 integrity_check failed: {}", integrity.join("; ")),
                },
            ));
        }
        let fks = v11
            .foreign_key_check()
            .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Db(e)))?;
        if !fks.is_empty() {
            return Err(MigrationError::new(
                stage,
                MigrationErrorKind::VerificationFailure {
                    domain: "V11Database".to_string(),
                    reason: format!("v11 foreign_key_check failed: {}", fks.join("; ")),
                },
            ));
        }
        // Exercise D6 read paths (status, stats, storage_coverage_matrix) on the migrated DB.
        let _ = v11
            .status(None)
            .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Db(e)))?;
        let _ = v11
            .stats(None)
            .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Db(e)))?;
        let _ = v11
            .storage_coverage_matrix()
            .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Db(e)))?;
    }

    // -----------------------------------------------------------------------
    // Stage 7: FinalizeAndPublish (fsync, re-verify source, atomic exclusive hard_link)
    // -----------------------------------------------------------------------
    let stage = MigrationStage::FinalizeAndPublish;
    run_hook(stage, hooks)?;

    // Always re-verify that the source DB and its sidecars were not modified at any point.
    verify_source_unchanged(&options.src_path, &captured.source_fingerprint, stage)?;

    let pending_domains: Vec<String> = domain_reports
        .iter()
        .filter_map(|d| match &d.status {
            DomainStatus::Implemented => None,
            DomainStatus::PendingGate { issue, .. } => Some(format!("{} ({issue})", d.id)),
        })
        .collect();

    let switch_eligibility_reason = if pending_domains.is_empty() {
        "run wingpv-cutover prepare for full verification before switching".to_string()
    } else {
        format!(
            "not switch-eligible: pending domains [{}]",
            pending_domains.join(", ")
        )
    };

    if options.dry_run {
        emit_progress(
            progress_log,
            hooks,
            stage,
            "dry-run complete; output not published and source verified unchanged",
            None,
            None,
        );
        return Ok(MigrationReport {
            src_path: options.src_path.clone(),
            dst_path: options.dst_path.clone(),
            dry_run: true,
            output_published: false,
            switch_eligible: false,
            switch_eligibility_reason,
            source_fingerprint: captured.source_fingerprint,
            wal_frames_applied: captured.wal_frames_applied,
            output_bytes: None,
            output_blake3: None,
            domains: domain_reports,
            progress_log: progress_log.clone(),
        });
    }

    emit_progress(
        progress_log,
        hooks,
        stage,
        "syncing staging database and publishing exclusively to output path",
        None,
        None,
    );

    // Sync, capture physical identity, and hash the staging file BEFORE publishing so
    // `publish_exclusive` (`fs::hard_link`) is the final fallible operation and cannot
    // misreport `output_published: false` or hash a concurrently swapped output path.
    let (staging_id, out_bytes, out_blake3) = {
        let mut f = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&staging_db_path)
            .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Io(e)))?;
        f.sync_all()
            .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Io(e)))?;
        let id = FileIdentity::from_file(&f);
        let (bytes, hash) = hash_open_file_blake3(&mut f, stage)?;
        (id, bytes, hash)
    };

    // Re-check source right before publishing.
    verify_source_unchanged(&options.src_path, &captured.source_fingerprint, stage)?;

    publish_exclusive(
        &staging_db_path,
        staging_id.as_ref(),
        &options.dst_path,
        stage,
    )?;

    // Staging TempDir is dropped here, removing only our private staging files.
    drop(staging_dir);

    emit_progress(
        progress_log,
        hooks,
        stage,
        format!(
            "published Schema v11 output ({out_bytes} bytes); switch_eligible=false"
        ),
        None,
        None,
    );

    Ok(MigrationReport {
        src_path: options.src_path.clone(),
        dst_path: options.dst_path.clone(),
        dry_run: false,
        output_published: true,
        switch_eligible: false,
        switch_eligibility_reason,
        source_fingerprint: captured.source_fingerprint,
        wal_frames_applied: captured.wal_frames_applied,
        output_bytes: Some(out_bytes),
        output_blake3: Some(out_blake3),
        domains: domain_reports,
        progress_log: progress_log.clone(),
    })
}
