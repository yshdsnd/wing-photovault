use crate::cli::*;
use crate::common::*;
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use rayon::prelude::*;
use serde::Serialize;
use tracing::warn;
use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::copy::safe_join_rel_path;
use wing_photovault_core::hashing::hash_file;
use wing_photovault_core::model::{
    Presence, StorageStatus,
};
use wing_photovault_core::safety_lock::LockMode;
use crate::common::job_session::{
    sleep_interruptible_cooldown, CooldownInterrupt, JobSession, JobSessionSpec,
};
use crate::storage_guard::resolve_expected_volume_id;
use wing_photovault_core::volume::{verify_volume_identity, VolumeCheck};
use wing_photovault_db::{
    ControlRequest, JobPriority, JobProgressUpdate, JournalEntryInput, JournalOpType, JournalState,
    ResumePolicy,
};

pub(crate) struct VerifyOpts<'a> {
    pub(crate) storage_filter: Option<&'a str>,
    pub(crate) path_prefix: Option<&'a str>,
    pub(crate) older_than_days: Option<u64>,
    pub(crate) limit: Option<usize>,
    pub(crate) cooldown_every: usize,
    pub(crate) cooldown_secs: u64,
    pub(crate) max_duration: Option<Duration>,
    pub(crate) ac_power_only: bool,
    pub(crate) dry_run: bool,
    pub(crate) quiet: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct VerifyAnomalyRow {
    pub(crate) file_id: i64,
    pub(crate) storage_id: String,
    pub(crate) rel_path: String,
    pub(crate) kind: String, // "corrupted" | "modified" | "missing" | "io_error"
    pub(crate) expected_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) actual_hash: Option<String>,
    pub(crate) message: String,
    pub(crate) healthy_copies_elsewhere: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct VerifyStorageReport {
    pub(crate) storage_id: String,
    pub(crate) skipped_offline: bool,
    pub(crate) dry_run: bool,
    pub(crate) checked: u64,
    pub(crate) ok: u64,
    pub(crate) corrupted: u64,
    pub(crate) modified: u64,
    pub(crate) missing: u64,
    pub(crate) io_errors: u64,
    pub(crate) bytes_read: u64,
    pub(crate) elapsed_ms: u128,
    pub(crate) truncated_by_budget: bool,
    pub(crate) anomalies: Vec<VerifyAnomalyRow>,
}


pub(crate) fn cmd_verify(config_path: &Path, opts: VerifyOpts<'_>, format: OutputFormat) -> Result<()> {
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let targets: Vec<&StorageConfig> = match opts.storage_filter {
        Some(id) => cfg.storages.iter().filter(|s| s.id == id).collect(),
        None => cfg.storages.iter().collect(),
    };
    if targets.is_empty() {
        anyhow::bail!("no matching storages configured in {}", config_path.display());
    }

    let cutoff_iso = opts
        .older_than_days
        .map(|days| -> Result<String> {
            let days_i64 = i64::try_from(days).map_err(|_| {
                anyhow::anyhow!("invalid --older-than-days={days}: out of representable range")
            })?;
            let delta = chrono::TimeDelta::try_days(days_i64).ok_or_else(|| {
                anyhow::anyhow!("invalid --older-than-days={days}: out of representable range")
            })?;
            let dt = chrono::Utc::now().checked_sub_signed(delta).ok_or_else(|| {
                anyhow::anyhow!("invalid --older-than-days={days}: out of representable range")
            })?;
            if dt.timestamp_nanos_opt().is_none() {
                anyhow::bail!("invalid --older-than-days={days}: out of representable range");
            }
            Ok(dt.to_rfc3339())
        })
        .transpose()?;
    let deadline = opts
        .max_duration
        .map(|d| {
            Instant::now().checked_add(d).ok_or_else(|| {
                anyhow::anyhow!("invalid --max-duration: duration overflows system clock")
            })
        })
        .transpose()?;
    let op_group_id = format!("verify-{}", chrono::Utc::now().timestamp_millis());

    let (mut job_session, mut db): (Option<JobSession>, _) = if !opts.dry_run {
        let declared_resources = JobSessionSpec::declare_resources(
            LockMode::Shared,
            targets.iter().map(|s| (s.id.clone(), LockMode::Shared)),
        );
        let initial_storage_locks = if opts.storage_filter.is_some() {
            vec![(targets[0].id.clone(), LockMode::Shared)]
        } else {
            Vec::new()
        };
        let args_json = {
            let mut argv = vec!["verify".to_string()];
            let mut safe = true;
            if let Some(st) = opts.storage_filter {
                let target = match opts.path_prefix.filter(|p| !p.is_empty()) {
                    Some(prefix) => format!("{st}:{prefix}"),
                    None => st.to_string(),
                };
                if target.starts_with('-') {
                    safe = false;
                } else {
                    argv.push(target);
                }
            }
            if let Some(days) = opts.older_than_days {
                argv.push(format!("--older-than-days={days}"));
            }
            if let Some(lim) = opts.limit.filter(|&n| n > 0) {
                argv.push(format!("--limit={lim}"));
            }
            if opts.cooldown_every > 0 {
                argv.push(format!("--cooldown-every={}", opts.cooldown_every));
            }
            if opts.cooldown_secs > 0 {
                argv.push(format!("--cooldown-secs={}", opts.cooldown_secs));
            }
            if let Some(dur) = opts.max_duration {
                argv.push(format!("--max-duration={}s", dur.as_secs().max(1)));
            }
            if opts.ac_power_only {
                argv.push("--ac-power-only".to_string());
            }
            if safe {
                super::jobs::build_resumable_args_json("verify", argv)
            } else {
                None
            }
        }
        .unwrap_or_else(|| {
            serde_json::json!({
                "storage": opts.storage_filter,
                "path_prefix": opts.path_prefix,
                "older_than_days": opts.older_than_days,
                "limit": opts.limit,
            })
            .to_string()
        });
        let (session, db) = JobSession::start(
            &cfg,
            JobSessionSpec {
                op_type: "verify".to_string(),
                op_group_id: Some(op_group_id.clone()),
                args_json,
                priority: JobPriority::Low,
                resume_policy: ResumePolicy::Auto,
                catalog_lock: LockMode::Shared,
                initial_storage_locks,
                declared_resources,
                progress_unit: "files".to_string(),
            },
        )?;
        (Some(session), db)
    } else {
        (None, catalog::preview(&cfg)?)
    };

    if opts.ac_power_only {
        if let Err((code, msg)) = wing_photovault_core::platform::evaluate_ac_power_gate(
            &wing_photovault_core::platform::detect_ac_power_state(),
        ) {
            drop(db);
            if let Some(session) = job_session {
                session.finish_blocked(Some(&msg), Some(code));
            }
            anyhow::bail!("{msg}");
        }
    }

    let mut last_power_check = Instant::now();
    let mut stopped_by_power: Option<(&'static str, String)> = None;
    let mut budget_exhausted = false;

    let mut targets = targets;
    let target_ids: Vec<&str> = targets.iter().map(|s| s.id.as_str()).collect();
    let last_failed_by_storage = db.select_verify_last_failed_by_storage(&target_ids)?;
    let multi_storage_budgeted =
        opts.max_duration.is_some() && opts.storage_filter.is_none() && targets.len() > 1;
    let mut staleness_by_storage: HashMap<String, wing_photovault_db::StorageVerifyStaleness> =
        HashMap::new();
    let mut run_unattempted_pass = false;
    if multi_storage_budgeted {
        staleness_by_storage = db.select_storage_verify_staleness_batch(
            &target_ids,
            cutoff_iso.as_deref(),
            &last_failed_by_storage,
        )?;
        let mut indexed: Vec<(usize, &StorageConfig, wing_photovault_db::StorageVerifyStaleness)> =
            Vec::with_capacity(targets.len());
        for (idx, storage) in targets.into_iter().enumerate() {
            let staleness = staleness_by_storage
                .get(&storage.id)
                .copied()
                .unwrap_or_default();
            if storage.root.is_dir() && staleness.unattempted_count > 0 {
                run_unattempted_pass = true;
            }
            indexed.push((idx, storage, staleness));
        }
        indexed.sort_by_key(|(idx, _, s)| {
            (
                s.unattempted_count == 0,
                s.oldest_attempt_at_ns.unwrap_or(i64::MAX),
                *idx,
            )
        });
        targets = indexed.into_iter().map(|(_, s, _)| s).collect();
    }

    let mut reports: Vec<VerifyStorageReport> = Vec::new();
    let mut report_index_by_storage: HashMap<String, usize> = HashMap::new();
    let mut offline_storages: HashSet<String> = HashSet::new();
    let mut checked_in_pass1: HashSet<i64> = HashSet::new();
    let mut checked_count_by_storage: HashMap<String, usize> = HashMap::new();

    let op_group_id = job_session
        .as_ref()
        .and_then(|s| s.op_group_id())
        .map(str::to_string)
        .unwrap_or(op_group_id);
    let mut stopped_by_control: Option<ControlRequest> = None;

    let passes: &[bool] = if run_unattempted_pass {
        &[true, false]
    } else {
        &[false]
    };

    'passes: for &unattempted_only in passes {
        for &storage in &targets {
            if offline_storages.contains(&storage.id) {
                continue;
            }
            if unattempted_only
                && staleness_by_storage
                    .get(&storage.id)
                    .is_some_and(|s| s.unattempted_count == 0)
            {
                continue;
            }
            let remaining_limit = opts.limit.map(|lim| {
                lim.saturating_sub(checked_count_by_storage.get(&storage.id).copied().unwrap_or(0))
            });
            if remaining_limit == Some(0) {
                continue;
            }

            let _storage_lock = if let Some(session) = job_session.as_mut() {
                let ctrl = session.poll_control_now();
                if ctrl != ControlRequest::None {
                    stopped_by_control = Some(ctrl);
                    break 'passes;
                }
                if opts.storage_filter.is_none() {
                    match session.acquire_storage_lock(&storage.id, LockMode::Shared) {
                        Ok(g) => Some(g),
                        Err(err) => {
                            let msg = err.to_string();
                            drop(db);
                            if let Some(s) = job_session.take() {
                                s.finish_blocked(Some(&msg), Some("LOCK_BUSY"));
                            }
                            return Err(err);
                        }
                    }
                } else {
                    None
                }
            } else {
                None
            };

            let started = Instant::now();
            // Offline != Missing invariant: never mark files missing if storage root is unreachable.
            if !storage.root.is_dir() {
                if !opts.dry_run {
                    db.upsert_storage(storage, &cfg.host.id, StorageStatus::Offline)?;
                }
                warn!(storage_id = %storage.id, root = %storage.root.display(), "storage offline; skipping verify");
                offline_storages.insert(storage.id.clone());
                let idx = reports.len();
                reports.push(VerifyStorageReport {
                    storage_id: storage.id.clone(),
                    skipped_offline: true,
                    dry_run: opts.dry_run,
                    checked: 0,
                    ok: 0,
                    corrupted: 0,
                    modified: 0,
                    missing: 0,
                    io_errors: 0,
                    bytes_read: 0,
                    elapsed_ms: started.elapsed().as_millis(),
                    truncated_by_budget: false,
                    anomalies: Vec::new(),
                });
                report_index_by_storage.insert(storage.id.clone(), idx);
                continue;
            }

            let expected_vid = resolve_expected_volume_id(&db, storage);
            match verify_volume_identity(&storage.root, expected_vid.as_deref()) {
                VolumeCheck::Matched(_) | VolumeCheck::Unconstrained { .. } => {}
                VolumeCheck::MissingMarker { expected } => {
                    if !opts.dry_run {
                        db.upsert_storage(storage, &cfg.host.id, StorageStatus::Offline)?;
                    }
                    warn!(
                        storage_id = %storage.id,
                        expected_volume_id = %expected,
                        "volume_id marker missing (Fail Closed); skipping verify"
                    );
                    offline_storages.insert(storage.id.clone());
                    let idx = reports.len();
                    reports.push(VerifyStorageReport {
                        storage_id: storage.id.clone(),
                        skipped_offline: true,
                        dry_run: opts.dry_run,
                        checked: 0,
                        ok: 0,
                        corrupted: 0,
                        modified: 0,
                        missing: 0,
                        io_errors: 0,
                        bytes_read: 0,
                        elapsed_ms: started.elapsed().as_millis(),
                        truncated_by_budget: false,
                        anomalies: Vec::new(),
                    });
                    report_index_by_storage.insert(storage.id.clone(), idx);
                    continue;
                }
                VolumeCheck::Mismatch { expected, found } => {
                    if !opts.dry_run {
                        db.upsert_storage(storage, &cfg.host.id, StorageStatus::Offline)?;
                    }
                    warn!(
                        storage_id = %storage.id,
                        expected_volume_id = %expected,
                        found_volume_id = %found,
                        "wrong removable volume mounted (Fail Closed); skipping verify"
                    );
                    offline_storages.insert(storage.id.clone());
                    let idx = reports.len();
                    reports.push(VerifyStorageReport {
                        storage_id: storage.id.clone(),
                        skipped_offline: true,
                        dry_run: opts.dry_run,
                        checked: 0,
                        ok: 0,
                        corrupted: 0,
                        modified: 0,
                        missing: 0,
                        io_errors: 0,
                        bytes_read: 0,
                        elapsed_ms: started.elapsed().as_millis(),
                        truncated_by_budget: false,
                        anomalies: Vec::new(),
                    });
                    report_index_by_storage.insert(storage.id.clone(), idx);
                    continue;
                }
            }

            if !opts.dry_run {
                db.upsert_storage(storage, &cfg.host.id, StorageStatus::Online)?;
            }

            let mut candidates = db.select_verify_candidates_with_attempts(
                &storage.id,
                opts.path_prefix,
                cutoff_iso.as_deref(),
                remaining_limit,
                last_failed_by_storage.get(&storage.id),
            )?;
            if unattempted_only {
                candidates.retain(|c| c.last_attempted_at.is_none());
            } else if !checked_in_pass1.is_empty() {
                candidates.retain(|c| !checked_in_pass1.contains(&c.file_id));
            }
            if multi_storage_budgeted && !unattempted_only && candidates.is_empty() {
                // Avoid creating a spurious empty report on pass 2 if pass 1 already covered it.
                if report_index_by_storage.contains_key(&storage.id) {
                    continue;
                }
            }
            let total = candidates.len() as u64;
            let workers = cfg.performance.workers_for_storage(storage).max(1);

        let pb = if opts.quiet || total == 0 {
            ProgressBar::hidden()
        } else {
            let p = ProgressBar::with_draw_target(Some(total), ProgressDrawTarget::stderr());
            p.set_style(
                ProgressStyle::with_template(
                    "[{elapsed_precise}] verify {prefix} {pos}/{len} ({percent}%) {msg}",
                )
                .unwrap_or_else(|_| ProgressStyle::default_bar()),
            );
            p.set_prefix(storage.id.clone());
            p
        };

        struct CheckAnomaly {
            cand: wing_photovault_db::VerifyCandidateRow,
            kind: &'static str,
            actual_hash: Option<String>,
            message: String,
            bytes_read: u64,
        }
        enum CheckResult {
            Ok {
                file_id: i64,
                bytes_read: u64,
            },
            Anomaly(Box<CheckAnomaly>),
        }

        let check_one = |cand: wing_photovault_db::VerifyCandidateRow| -> CheckResult {
            let abs_path = match safe_join_rel_path(&storage.root, &cand.rel_path, false) {
                Ok(p) => p,
                Err(err) => {
                    return CheckResult::Anomaly(Box::new(CheckAnomaly {
                        cand,
                        kind: "io_error",
                        actual_hash: None,
                        message: format!("invalid rel_path: {err}"),
                        bytes_read: 0,
                    }));
                }
            };
            let meta = match std::fs::metadata(&abs_path) {
                Ok(m) => m,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    return CheckResult::Anomaly(Box::new(CheckAnomaly {
                        cand,
                        kind: "missing",
                        actual_hash: None,
                        message: "file missing on online storage".to_string(),
                        bytes_read: 0,
                    }));
                }
                Err(err) => {
                    return CheckResult::Anomaly(Box::new(CheckAnomaly {
                        cand,
                        kind: "io_error",
                        actual_hash: None,
                        message: format!("metadata error: {err}"),
                        bytes_read: 0,
                    }));
                }
            };
            let disk_size = meta.len();
            let disk_mtime = meta.modified().map(system_time_to_unix_ns).unwrap_or(0);

            match hash_file(&abs_path, cand.hash_algo, false) {
                Ok(h) => {
                    if h.hash_hex == cand.expected_hash {
                        CheckResult::Ok {
                            file_id: cand.file_id,
                            bytes_read: h.bytes_read,
                        }
                    } else if disk_size == cand.byte_size && disk_mtime == cand.mtime_ns {
                        CheckResult::Anomaly(Box::new(CheckAnomaly {
                            cand,
                            kind: "corrupted",
                            actual_hash: Some(h.hash_hex),
                            message: "silent bit-rot: hash mismatch with unchanged size and mtime"
                                .to_string(),
                            bytes_read: h.bytes_read,
                        }))
                    } else {
                        let message = format!(
                            "file modified outside WING (size {} -> {}, mtime {} -> {})",
                            cand.byte_size, disk_size, cand.mtime_ns, disk_mtime
                        );
                        CheckResult::Anomaly(Box::new(CheckAnomaly {
                            cand,
                            kind: "modified",
                            actual_hash: Some(h.hash_hex),
                            message,
                            bytes_read: h.bytes_read,
                        }))
                    }
                }
                Err(err) => CheckResult::Anomaly(Box::new(CheckAnomaly {
                    cand,
                    kind: "io_error",
                    actual_hash: None,
                    message: format!("read/hash error: {err}"),
                    bytes_read: 0,
                })),
            }
        };

        let mut ok_ids: Vec<i64> = Vec::new();
        let mut ok_count = 0u64;
        let mut corrupted_count = 0u64;
        let mut modified_count = 0u64;
        let mut missing_count = 0u64;
        let mut io_error_count = 0u64;
        let mut bytes_read_total = 0u64;
        let mut anomalies: Vec<VerifyAnomalyRow> = Vec::new();

        let cooldown_enabled = opts.cooldown_every > 0 && opts.cooldown_secs > 0;
        let base_chunk_size = (workers.max(1) * 4).clamp(4, 64);
        let db_flush_batch = cfg.performance.db_batch_size.max(1);
        let mut processed_since_cooldown: usize = 0;

        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(workers)
            .build()
            .context("failed to build verify thread pool")?;

        let mut storage_truncated_by_budget = false;
        let mut cand_iter = candidates.into_iter();
        loop {
            if deadline.is_some_and(|dl| Instant::now() >= dl) {
                storage_truncated_by_budget = true;
                budget_exhausted = true;
                break;
            }
            if opts.ac_power_only && last_power_check.elapsed() >= Duration::from_secs(10) {
                last_power_check = Instant::now();
                if let Err((code, msg)) = wing_photovault_core::platform::evaluate_ac_power_gate(
                    &wing_photovault_core::platform::detect_ac_power_state(),
                ) {
                    stopped_by_power = Some((code, msg));
                    break;
                }
            }
            let take_n = if cooldown_enabled {
                let remaining_until_cooldown = opts
                    .cooldown_every
                    .saturating_sub(processed_since_cooldown)
                    .max(1);
                base_chunk_size.min(remaining_until_cooldown)
            } else {
                base_chunk_size
            };
            let chunk: Vec<_> = cand_iter.by_ref().take(take_n).collect();
            if chunk.is_empty() {
                break;
            }
            let chunk_len = chunk.len();
            let results: Vec<CheckResult> =
                pool.install(|| chunk.into_par_iter().map(check_one).collect());

            for res in results {
                pb.inc(1);
                match res {
                    CheckResult::Ok {
                        file_id,
                        bytes_read,
                    } => {
                        if unattempted_only {
                            checked_in_pass1.insert(file_id);
                        }
                        ok_count += 1;
                        bytes_read_total += bytes_read;
                        ok_ids.push(file_id);
                    }
                    CheckResult::Anomaly(anom) => {
                        let CheckAnomaly {
                            cand,
                            kind,
                            actual_hash,
                            message,
                            bytes_read,
                        } = *anom;
                        if unattempted_only {
                            checked_in_pass1.insert(cand.file_id);
                        }
                        bytes_read_total += bytes_read;
                        match kind {
                            "corrupted" => {
                                corrupted_count += 1;
                                if !opts.dry_run {
                                    db.mark_file_presence(cand.file_id, Presence::Corrupted)?;
                                }
                            }
                            "missing" => {
                                missing_count += 1;
                                if !opts.dry_run {
                                    db.mark_file_presence(cand.file_id, Presence::Missing)?;
                                }
                            }
                            "modified" => modified_count += 1,
                            _ => io_error_count += 1,
                        }
                        if !opts.dry_run {
                            db.insert_journal_entry(&JournalEntryInput {
                                op_group_id: op_group_id.clone(),
                                op_type: JournalOpType::Verify,
                                state: JournalState::Failed,
                                host_id: Some(cfg.host.id.clone()),
                                asset_id: cand.asset_id,
                                file_id: Some(cand.file_id),
                                src_storage_id: Some(cand.storage_id.clone()),
                                src_rel_path: Some(cand.rel_path.clone()),
                                dst_storage_id: None,
                                dst_rel_path: None,
                                expected_algo: Some(cand.hash_algo.as_str().to_string()),
                                expected_hash: Some(cand.expected_hash.clone()),
                                actual_hash: actual_hash.clone(),
                                byte_size: Some(cand.byte_size as i64),
                                error_message: Some(format!("[{kind}] {message}")),
                            })?;
                        }
                        let healthy_copies =
                            db.find_healthy_copies_elsewhere(cand.content_id, cand.file_id)?;
                        anomalies.push(VerifyAnomalyRow {
                            file_id: cand.file_id,
                            storage_id: cand.storage_id,
                            rel_path: cand.rel_path,
                            kind: kind.to_string(),
                            expected_hash: cand.expected_hash,
                            actual_hash,
                            message,
                            healthy_copies_elsewhere: healthy_copies,
                        });
                    }
                }
            }

            if !opts.dry_run && ok_ids.len() >= db_flush_batch {
                db.record_verify_ok_batch(&ok_ids)?;
                ok_ids.clear();
            }

            let secs = started.elapsed().as_secs_f64().max(0.001);
            let mb_s = (bytes_read_total as f64 / 1_000_000.0) / secs;
            pb.set_message(format!("{}, {:.1} MB/s", human_bytes(bytes_read_total), mb_s));

            let checked_so_far =
                ok_count + corrupted_count + modified_count + missing_count + io_error_count;
            if let Some(session) = job_session.as_mut() {
                session.report_progress(JobProgressUpdate {
                    phase: Some(format!("verifying:{}", storage.id)),
                    progress_done: checked_so_far,
                    progress_total: Some(total),
                    progress_unit: Some("files".to_string()),
                    bytes_done: bytes_read_total,
                    bytes_total: None,
                    rate_bps: (secs > 0.05 && bytes_read_total > 0)
                        .then_some((bytes_read_total as f64 / secs) as u64),
                    eta_secs: None,
                    message: None,
                });
                let ctrl = session.poll_control_now();
                if ctrl != ControlRequest::None {
                    stopped_by_control = Some(ctrl);
                    break;
                }
            }

            if deadline.is_some_and(|dl| Instant::now() >= dl) {
                storage_truncated_by_budget = true;
                budget_exhausted = true;
                break;
            }
            if opts.ac_power_only && last_power_check.elapsed() >= Duration::from_secs(10) {
                last_power_check = Instant::now();
                if let Err((code, msg)) = wing_photovault_core::platform::evaluate_ac_power_gate(
                    &wing_photovault_core::platform::detect_ac_power_state(),
                ) {
                    stopped_by_power = Some((code, msg));
                    break;
                }
            }

            processed_since_cooldown += chunk_len;
            if cooldown_enabled && processed_since_cooldown >= opts.cooldown_every {
                processed_since_cooldown = 0;
                if cand_iter.len() > 0 {
                    if let Some(dl) = deadline {
                        let now = Instant::now();
                        if now >= dl
                            || dl.saturating_duration_since(now)
                                <= Duration::from_secs(opts.cooldown_secs)
                        {
                            storage_truncated_by_budget = true;
                            budget_exhausted = true;
                            break;
                        }
                    }
                    if !opts.dry_run && !ok_ids.is_empty() {
                        db.record_verify_ok_batch(&ok_ids)?;
                        ok_ids.clear();
                    }
                    pb.set_message(format!("cooling down {}s", opts.cooldown_secs));
                    match sleep_interruptible_cooldown(
                        Duration::from_secs(opts.cooldown_secs),
                        deadline,
                        opts.ac_power_only,
                        &mut last_power_check,
                        Duration::from_secs(10),
                        || {
                            job_session
                                .as_mut()
                                .map_or(ControlRequest::None, |s| s.poll_control_now())
                        },
                        wing_photovault_core::platform::detect_ac_power_state,
                    ) {
                        CooldownInterrupt::Completed => {}
                        CooldownInterrupt::Control(ctrl) => {
                            stopped_by_control = Some(ctrl);
                            break;
                        }
                        CooldownInterrupt::DeadlineReached => {
                            storage_truncated_by_budget = true;
                            budget_exhausted = true;
                            break;
                        }
                        CooldownInterrupt::PowerGateFailed(code, msg) => {
                            stopped_by_power = Some((code, msg));
                            break;
                        }
                    }
                }
            }
        }

        if !opts.dry_run && !ok_ids.is_empty() {
            db.record_verify_ok_batch(&ok_ids)?;
            ok_ids.clear();
        }

        pb.finish_and_clear();

        let checked_total =
            ok_count + corrupted_count + modified_count + missing_count + io_error_count;
        *checked_count_by_storage.entry(storage.id.clone()).or_default() += checked_total as usize;
        if let Some(&idx) = report_index_by_storage.get(&storage.id) {
            let existing = &mut reports[idx];
            existing.checked += checked_total;
            existing.ok += ok_count;
            existing.corrupted += corrupted_count;
            existing.modified += modified_count;
            existing.missing += missing_count;
            existing.io_errors += io_error_count;
            existing.bytes_read += bytes_read_total;
            existing.elapsed_ms += started.elapsed().as_millis();
            existing.truncated_by_budget |= storage_truncated_by_budget;
            existing.anomalies.extend(anomalies);
        } else {
            let idx = reports.len();
            reports.push(VerifyStorageReport {
                storage_id: storage.id.clone(),
                skipped_offline: false,
                dry_run: opts.dry_run,
                checked: checked_total,
                ok: ok_count,
                corrupted: corrupted_count,
                modified: modified_count,
                missing: missing_count,
                io_errors: io_error_count,
                bytes_read: bytes_read_total,
                elapsed_ms: started.elapsed().as_millis(),
                truncated_by_budget: storage_truncated_by_budget,
                anomalies,
            });
            report_index_by_storage.insert(storage.id.clone(), idx);
        }

        if stopped_by_control.is_some() || stopped_by_power.is_some() || budget_exhausted {
            break 'passes;
        }
        }
    }

    match format {
        OutputFormat::Json => {
            crate::common::print_json(&reports)?;
        }
        OutputFormat::Jsonl => {
            crate::common::print_json_lines(&reports)?;
        }
        OutputFormat::Text => {
            for r in &reports {
                let prefix = if r.dry_run { "[dry-run] " } else { "" };
                if r.skipped_offline {
                    println!("{prefix}[{}] OFFLINE (skipped; no files marked missing)", r.storage_id);
                    continue;
                }
                let budget_note = if r.truncated_by_budget {
                    " [budget_reached]"
                } else {
                    ""
                };
                println!(
                    "{prefix}[{}] checked={} ok={} corrupted={} modified={} missing={} io_errors={} read={} ({:.2}s){budget_note}",
                    r.storage_id,
                    r.checked,
                    r.ok,
                    r.corrupted,
                    r.modified,
                    r.missing,
                    r.io_errors,
                    human_bytes(r.bytes_read),
                    r.elapsed_ms as f64 / 1000.0
                );
                for a in &r.anomalies {
                    let backup_note = if a.healthy_copies_elsewhere.is_empty() {
                        "NO other healthy copy in catalog!".to_string()
                    } else {
                        format!("healthy copy: {}", a.healthy_copies_elsewhere.join(", "))
                    };
                    println!(
                        "  - [{}] {} — {} ({})",
                        a.kind, a.rel_path, a.message, backup_note
                    );
                }
            }
        }
    }

    // Close the SQLite catalog connection before releasing Catalog(Shared).
    drop(db);

    if let Some((code, msg)) = stopped_by_power {
        if let Some(session) = job_session {
            session.finish_blocked(Some(&msg), Some(code));
        }
        anyhow::bail!("{msg}");
    }
    if let Some(session) = job_session {
        if let Some(ctrl) = stopped_by_control {
            session.finish_control(ctrl, Some("verify stopped by control request"));
        } else {
            let msg = budget_exhausted.then_some("verify stopped cleanly at --max-duration budget");
            session.finish_completed(msg);
        }
    }

    Ok(())
}


