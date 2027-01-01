use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use serde::Serialize;
use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::copy::{
    safe_join_rel_path, verified_copy_file, CopyStatus, VerifiedCopyResult,
};
use wing_photovault_core::model::{FileRole, StorageStatus};
use wing_photovault_core::platform::available_disk_bytes;
use wing_photovault_core::safety_lock::{LockMode, SafetyLockGuard};
use wing_photovault_db::{
    ControlRequest, Database, JobPriority, JobProgressUpdate, JobResourceSpec, JournalEntryInput,
    JournalOpType, JournalState, ResourceKind, ResumePolicy, ScanRunSummary, UpsertFileInput,
};

use crate::cli::OutputFormat;
use crate::common::job_session::{
    sleep_interruptible_cooldown, CooldownInterrupt, JobSession, JobSessionSpec,
};
use crate::common::{catalog, human_bytes, refresh_summaries_with_spinner};
use crate::storage_guard::{
    check_storage_policy, ensure_storage_online, verify_storage_volume, StoragePolicy,
};

use super::render::render_sync_backup_report;

struct BackupDispatchGateState {
    permits: usize,
    stopped: bool,
}

pub(super) struct BackupDispatchGate {
    state: Mutex<BackupDispatchGateState>,
    cvar: Condvar,
}

impl BackupDispatchGate {
    pub(super) fn new(initial_permits: usize) -> Self {
        Self {
            state: Mutex::new(BackupDispatchGateState {
                permits: initial_permits,
                stopped: false,
            }),
            cvar: Condvar::new(),
        }
    }

    pub(super) fn acquire_permit(&self) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while st.permits == 0 && !st.stopped {
            st = self.cvar.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        if st.stopped {
            return false;
        }
        st.permits -= 1;
        true
    }

    pub(super) fn grant_permits(&self, count: usize) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.stopped {
                st.permits = st.permits.saturating_add(count);
            }
        }
        self.cvar.notify_all();
    }

    pub(super) fn stop(&self) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.stopped = true;
        }
        self.cvar.notify_all();
    }
}

pub(crate) struct SyncBackupOpts<'a> {
    pub(crate) dst_storage_id: &'a str,
    pub(crate) from_storage_id: Option<&'a str>,
    pub(crate) from_path_prefix: Option<&'a str>,
    pub(crate) path_contains: Option<&'a str>,
    pub(crate) path_regex: Option<&'a str>,
    pub(crate) include_sidecars: bool,
    pub(crate) skip_exported: bool,
    pub(crate) limit: Option<usize>,
    pub(crate) cooldown_every: usize,
    pub(crate) cooldown_secs: u64,
    pub(crate) ac_power_only: bool,
    pub(crate) dry_run: bool,
    pub(crate) quiet: bool,
    pub(crate) emit_output: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct SyncBackupItemResult {
    pub(crate) src_storage_id: String,
    pub(crate) rel_path: String,
    pub(crate) byte_size: u64,
    pub(crate) status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct SyncBackupReport {
    pub(crate) dry_run: bool,
    pub(crate) dst_storage_id: String,
    pub(crate) dst_failure_domain: String,
    pub(crate) candidates: u64,
    pub(crate) copied: u64,
    pub(crate) would_copy: u64,
    pub(crate) skipped_identical: u64,
    pub(crate) skipped_source_offline: u64,
    pub(crate) conflicts: u64,
    pub(crate) errors: u64,
    pub(crate) bytes_copied: u64,
    #[serde(default)]
    pub(crate) stopped_min_free_gb: bool,
    #[serde(default)]
    pub(crate) skipped_min_free_gb: u64,
    pub(crate) elapsed_ms: u128,
    pub(crate) items: Vec<SyncBackupItemResult>,
}

impl SyncBackupReport {
    pub(super) fn has_failures(&self) -> bool {
        self.errors > 0 || self.conflicts > 0 || self.skipped_source_offline > 0
    }
}

pub(super) fn resolve_sync_workers(
    cfg: &Config,
    dst_storage: &StorageConfig,
    dry_run: bool,
    cooldown_every: usize,
    cooldown_secs: u64,
) -> usize {
    if dry_run || (cooldown_every > 0 && cooldown_secs > 0) {
        1
    } else {
        cfg.performance.workers_for_storage(dst_storage).max(1)
    }
}

struct SyncTask {
    cand: wing_photovault_db::SyncBackupCandidateRow,
    src_abs: PathBuf,
    dst_abs: PathBuf,
}

fn plan_sync_tasks(
    candidates: Vec<wing_photovault_db::SyncBackupCandidateRow>,
    storage_map: &std::collections::HashMap<&str, &StorageConfig>,
    dst_storage: &StorageConfig,
    free_budget_bytes: Option<u64>,
    pb: &ProgressBar,
    report: &mut SyncBackupReport,
) -> Vec<SyncTask> {
    let mut tasks: Vec<SyncTask> = Vec::with_capacity(candidates.len());
    let mut planned_new_bytes: u64 = 0;
    for cand in candidates {
        let Some(src_st) = storage_map.get(cand.src_storage_id.as_str()) else {
            report.skipped_source_offline += 1;
            pb.inc(1);
            continue;
        };
        if !src_st.root.is_dir() {
            report.skipped_source_offline += 1;
            pb.inc(1);
            continue;
        }
        let src_abs = match safe_join_rel_path(&src_st.root, &cand.rel_path, false) {
            Ok(p) => p,
            Err(err) => {
                report.errors += 1;
                report.items.push(SyncBackupItemResult {
                    src_storage_id: cand.src_storage_id,
                    rel_path: cand.rel_path,
                    byte_size: cand.byte_size,
                    status: "error".into(),
                    detail: Some(err),
                });
                pb.inc(1);
                continue;
            }
        };
        let dst_abs = match safe_join_rel_path(&dst_storage.root, &cand.rel_path, false) {
            Ok(p) => p,
            Err(err) => {
                report.errors += 1;
                report.items.push(SyncBackupItemResult {
                    src_storage_id: cand.src_storage_id,
                    rel_path: cand.rel_path,
                    byte_size: cand.byte_size,
                    status: "error".into(),
                    detail: Some(err),
                });
                pb.inc(1);
                continue;
            }
        };
        if let Some(budget) = free_budget_bytes {
            if !dst_abs.exists() && planned_new_bytes.saturating_add(cand.byte_size) > budget {
                report.stopped_min_free_gb = true;
                report.skipped_min_free_gb += 1;
                pb.inc(1);
                continue;
            }
            if !dst_abs.exists() {
                planned_new_bytes = planned_new_bytes.saturating_add(cand.byte_size);
            }
        }
        tasks.push(SyncTask {
            cand,
            src_abs,
            dst_abs,
        });
    }
    tasks
}

pub(crate) fn cmd_sync_backup(
    config_path: &Path,
    opts: SyncBackupOpts<'_>,
    format: OutputFormat,
) -> Result<SyncBackupReport> {
    cmd_sync_backup_with_power_check(
        config_path,
        opts,
        format,
        wing_photovault_core::platform::detect_ac_power_state,
        Duration::from_secs(10),
    )
}

pub(crate) fn cmd_sync_backup_with_power_check<F>(
    config_path: &Path,
    opts: SyncBackupOpts<'_>,
    format: OutputFormat,
    power_check: F,
    power_check_interval: Duration,
) -> Result<SyncBackupReport>
where
    F: Fn() -> wing_photovault_core::platform::PowerSourceState,
{
    cmd_sync_backup_with_hooks(
        config_path,
        opts,
        format,
        power_check,
        power_check_interval,
        || Ok(()),
    )
}

pub(super) fn cmd_sync_backup_with_hooks<F, FFlush>(
    config_path: &Path,
    opts: SyncBackupOpts<'_>,
    format: OutputFormat,
    power_check: F,
    power_check_interval: Duration,
    mut on_flush: FFlush,
) -> Result<SyncBackupReport>
where
    F: Fn() -> wing_photovault_core::platform::PowerSourceState,
    FFlush: FnMut() -> Result<()>,
{
    let started = Instant::now();
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let Some(dst_storage) = cfg.storages.iter().find(|s| s.id == opts.dst_storage_id) else {
        anyhow::bail!(
            "destination storage '{}' is not configured in {}",
            opts.dst_storage_id,
            config_path.display()
        );
    };

    // Core Safety Invariant (Fail Closed):
    // Only allow `backup` into a writable, non-sealed Managed Backup storage (NEVER external/read_only/sealed!).
    check_storage_policy(dst_storage, StoragePolicy::BackupWrite, "destination")?;
    ensure_storage_online(dst_storage, "destination backup")?;

    let op_group_id = format!("backup-{}", chrono::Utc::now().timestamp_millis());
    let (mut job_session, mut db): (Option<JobSession>, _) = if !opts.dry_run {
        let mut initial_storage_locks = vec![(dst_storage.id.clone(), LockMode::Exclusive)];
        let mut declared_resources = vec![
            JobResourceSpec {
                kind: ResourceKind::Catalog,
                id: "catalog".to_string(),
                mode: LockMode::Shared,
            },
            JobResourceSpec {
                kind: ResourceKind::Storage,
                id: dst_storage.id.clone(),
                mode: LockMode::Exclusive,
            },
        ];
        if let Some(from_id) = opts.from_storage_id {
            if from_id != dst_storage.id {
                initial_storage_locks.push((from_id.to_string(), LockMode::Shared));
                declared_resources.push(JobResourceSpec {
                    kind: ResourceKind::Storage,
                    id: from_id.to_string(),
                    mode: LockMode::Shared,
                });
            }
        }
        let args_json = {
            let mut argv = vec!["backup".to_string()];
            let mut safe = true;
            if let Some(from_id) = opts.from_storage_id {
                let target = match opts.from_path_prefix.filter(|p| !p.is_empty()) {
                    Some(prefix) => format!("{from_id}:{prefix}"),
                    None => from_id.to_string(),
                };
                if target.starts_with('-') {
                    safe = false;
                } else {
                    argv.push(target);
                }
            }
            argv.push(format!("--to={}", dst_storage.id));
            if let Some(p) = opts.path_contains.filter(|s| !s.is_empty()) {
                argv.push(format!("--path={p}"));
            }
            if let Some(r) = opts.path_regex.filter(|s| !s.is_empty()) {
                argv.push(format!("--path-regex={r}"));
            }
            if opts.skip_exported {
                argv.push("--skip-exported".to_string());
            }
            if !opts.include_sidecars {
                argv.push("--no-sidecars".to_string());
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
            if opts.ac_power_only {
                argv.push("--ac-power-only".to_string());
            }
            if safe {
                crate::commands::jobs::build_resumable_args_json("backup", argv)
            } else {
                None
            }
        }
        .unwrap_or_else(|| {
            serde_json::json!({
                "dst_storage_id": dst_storage.id,
                "from_storage_id": opts.from_storage_id,
                "from_path_prefix": opts.from_path_prefix,
                "include_sidecars": opts.include_sidecars,
                "skip_exported": opts.skip_exported,
                "limit": opts.limit,
            })
            .to_string()
        });
        let (session, db) = JobSession::start(
            &cfg,
            JobSessionSpec {
                op_type: "backup".to_string(),
                op_group_id: Some(op_group_id.clone()),
                args_json,
                priority: JobPriority::Normal,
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
        if let Err((code, msg)) =
            wing_photovault_core::platform::evaluate_ac_power_gate(&power_check())
        {
            drop(db);
            if let Some(session) = job_session {
                session.finish_blocked(Some(&msg), Some(code));
            }
            anyhow::bail!("{msg}");
        }
    }

    verify_storage_volume(&db, dst_storage, "destination backup")?;
    let op_group_id = job_session
        .as_ref()
        .and_then(|s| s.op_group_id())
        .map(str::to_string)
        .unwrap_or(op_group_id);

    if !opts.dry_run {
        db.upsert_storage(dst_storage, &cfg.host.id, StorageStatus::Online)?;
    }

    let dst_domain = dst_storage.effective_backup_domain().to_string();

    let candidates = db.select_sync_backup_candidates_filtered(
        &dst_storage.id,
        &dst_domain,
        opts.from_storage_id,
        opts.from_path_prefix,
        opts.path_contains,
        opts.path_regex,
        opts.include_sidecars,
        opts.skip_exported,
        opts.limit,
    )?;

    // Enforce `min_free_gb` guard (Fail Closed if free space cannot be queried when configured).
    let free_budget_bytes: Option<u64> = if let Some(min_gb) = dst_storage.min_free_gb {
        let min_bytes = min_gb.saturating_mul(1024 * 1024 * 1024);
        let avail = available_disk_bytes(&dst_storage.root).ok_or_else(|| {
            anyhow::anyhow!(
                "unable to determine available free space on '{}' ({}) to enforce min_free_gb={} GB (Fail Closed)",
                dst_storage.id,
                dst_storage.root.display(),
                min_gb
            )
        })?;
        Some(avail.saturating_sub(min_bytes))
    } else {
        None
    };

    let storage_map: std::collections::HashMap<&str, &StorageConfig> = cfg
        .storages
        .iter()
        .map(|s| (s.id.as_str(), s))
        .collect();

    let total = candidates.len() as u64;
    let pb = if opts.quiet || total == 0 {
        ProgressBar::hidden()
    } else {
        let p = ProgressBar::with_draw_target(Some(total), ProgressDrawTarget::stderr());
        p.set_style(
            ProgressStyle::with_template(
                "[{elapsed_precise}] backup {pos}/{len} ({percent}%) {msg} ETA {eta}",
            )
            .unwrap_or_else(|_| ProgressStyle::default_bar()),
        );
        p
    };

    let mut report = SyncBackupReport {
        dry_run: opts.dry_run,
        dst_storage_id: dst_storage.id.clone(),
        dst_failure_domain: dst_domain,
        candidates: total,
        copied: 0,
        would_copy: 0,
        skipped_identical: 0,
        skipped_source_offline: 0,
        conflicts: 0,
        errors: 0,
        bytes_copied: 0,
        stopped_min_free_gb: false,
        skipped_min_free_gb: 0,
        elapsed_ms: 0,
        items: Vec::new(),
    };

    let tasks = plan_sync_tasks(
        candidates,
        &storage_map,
        dst_storage,
        free_budget_bytes,
        &pb,
        &mut report,
    );

    // When `from_storage_id` was omitted, lock discovered source storages (Shared) in sorted order
    // before spawning worker threads.
    let _src_storage_locks: Vec<SafetyLockGuard> = if opts.from_storage_id.is_none() {
        if let Some(session) = job_session.as_ref() {
            let src_ids: BTreeSet<String> = tasks
                .iter()
                .map(|t| t.cand.src_storage_id.clone())
                .filter(|id| id != &dst_storage.id)
                .collect();
            let src_specs: Vec<JobResourceSpec> = src_ids
                .iter()
                .map(|sid| JobResourceSpec {
                    kind: ResourceKind::Storage,
                    id: sid.clone(),
                    mode: LockMode::Shared,
                })
                .collect();
            // Persist ALL discovered source storages BEFORE acquiring locks so even a `LockBusy`
            // Blocked job retains them for `jobs resume` validation.
            if let Err(err) = session.record_resources(&src_specs) {
                let msg = err.to_string();
                drop(db);
                if let Some(s) = job_session.take() {
                    s.finish_failed(Some(&msg), Some("JOB_LEDGER_ERROR"));
                }
                return Err(err);
            }
            let mut guards = Vec::with_capacity(src_ids.len());
            for sid in &src_ids {
                match session.acquire_storage_lock(sid, LockMode::Shared) {
                    Ok(g) => {
                        guards.push(g);
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        drop(guards);
                        drop(db);
                        if let Some(s) = job_session.take() {
                            s.finish_blocked(Some(&msg), Some("LOCK_BUSY"));
                        }
                        return Err(err);
                    }
                }
            }
            // Verify dynamically discovered source storages after acquiring their Shared locks and
            // before starting the scan run or copying any file (Fail Closed).
            for sid in &src_ids {
                if let Err(err) = crate::commands::jobs::verify_single_storage_for_resume(
                    &cfg,
                    &db,
                    sid,
                    "backup source",
                ) {
                    let msg = err.to_string();
                    drop(guards);
                    drop(db);
                    if let Some(s) = job_session.take() {
                        s.finish_blocked(Some(&msg), Some("PRECHECK_FAILED"));
                    }
                    return Err(err);
                }
            }
            guards
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    // Re-check AC power after candidate planning and dynamic source lock acquisition, before
    // starting a scan run or spawning copy workers.
    if opts.ac_power_only {
        if let Err((code, msg)) =
            wing_photovault_core::platform::evaluate_ac_power_gate(&power_check())
        {
            drop(_src_storage_locks);
            drop(db);
            if let Some(session) = job_session {
                session.finish_blocked(Some(&msg), Some(code));
            }
            anyhow::bail!("{msg}");
        }
    }

    let workers = resolve_sync_workers(
        &cfg,
        dst_storage,
        opts.dry_run,
        opts.cooldown_every,
        opts.cooldown_secs,
    );
    let flush_batch_size = cfg.performance.db_batch_size.clamp(1, 100);
    let scan_run_id = if !opts.dry_run && !tasks.is_empty() {
        Some(db.start_scan_run(&dst_storage.id, "sync-backup")?)
    } else {
        None
    };

    let mut pending_db_inputs: Vec<UpsertFileInput> = Vec::with_capacity(flush_batch_size);
    let mut pending_journals: Vec<JournalEntryInput> = Vec::with_capacity(flush_batch_size);
    let mut total_db_added: u64 = 0;
    let mut total_db_updated: u64 = 0;
    let mut since_cooldown = 0usize;
    let copy_started = Instant::now();

    let mut flush_batches = |db: &mut Database,
                             scan_run_id: Option<i64>,
                             pending_journals: &mut Vec<JournalEntryInput>,
                             pending_db_inputs: &mut Vec<UpsertFileInput>,
                             total_db_added: &mut u64,
                             total_db_updated: &mut u64|
     -> Result<()> {
        if !pending_journals.is_empty() || !pending_db_inputs.is_empty() {
            on_flush()?;
            let rid = scan_run_id.context("backup batch requires a scan run")?;
            let batch = db.upsert_scanned_batch_with_journal(
                pending_db_inputs,
                rid,
                pending_journals,
            )?;
            *total_db_added += batch.added;
            *total_db_updated += batch.updated;
            pending_journals.clear();
            pending_db_inputs.clear();
        }
        Ok(())
    };

    let task_queue = Mutex::new(std::collections::VecDeque::from(tasks));
    let dry_run_flag = opts.dry_run;
    let stop_requested = AtomicBool::new(false);
    let cooldown_enabled = !opts.dry_run && opts.cooldown_every > 0 && opts.cooldown_secs > 0;
    let dispatch_gate = BackupDispatchGate::new(if cooldown_enabled {
        opts.cooldown_every
    } else {
        usize::MAX
    });
    let mut stopped_by_control: Option<ControlRequest> = None;
    let mut stopped_by_power: Option<(&'static str, String)> = None;
    let mut last_power_check = Instant::now();
    let job_session_ref = &mut job_session;
    let stopped_ref = &mut stopped_by_control;
    let stopped_power_ref = &mut stopped_by_power;
    let last_power_ref = &mut last_power_check;
    let ac_power_only = opts.ac_power_only;

    let scope_res: Result<()> = thread::scope(|s| {
        let (tx, rx) = mpsc::sync_channel::<(SyncTask, VerifiedCopyResult)>(workers * 4);
        let gate_ref = &dispatch_gate;
        for _ in 0..workers {
            let tx_w = tx.clone();
            let q_ref = &task_queue;
            let stop_ref = &stop_requested;
            s.spawn(move || loop {
                if stop_ref.load(Ordering::Acquire) {
                    break;
                }
                if cooldown_enabled && !gate_ref.acquire_permit() {
                    break;
                }
                if stop_ref.load(Ordering::Acquire) {
                    break;
                }
                let next_task = {
                    let mut guard = q_ref.lock().unwrap_or_else(|e| e.into_inner());
                    guard.pop_front()
                };
                let Some(task) = next_task else {
                    break;
                };
                let copy_res = verified_copy_file(
                    &task.src_abs,
                    &task.dst_abs,
                    task.cand.hash_algo,
                    Some(&task.cand.hash_hex),
                    dry_run_flag,
                );
                if tx_w.send((task, copy_res)).is_err() {
                    break;
                }
            });
        }
        drop(tx);

        let drain_res: Result<()> = (|| {
            loop {
                let recv_msg = rx.recv_timeout(Duration::from_millis(500));
                let (task, copy_res) = match recv_msg {
                    Ok(item) => item,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if let Some(session) = job_session_ref.as_mut() {
                            if stopped_ref.is_none() && stopped_power_ref.is_none() {
                                let ctrl = session.poll_control();
                                if ctrl != ControlRequest::None {
                                    *stopped_ref = Some(ctrl);
                                    stop_requested.store(true, Ordering::Release);
                                    if let Ok(mut guard) = task_queue.lock() {
                                        guard.clear();
                                    }
                                    gate_ref.stop();
                                }
                            }
                        }
                        if ac_power_only
                            && stopped_ref.is_none()
                            && stopped_power_ref.is_none()
                            && last_power_ref.elapsed() >= power_check_interval
                        {
                            *last_power_ref = Instant::now();
                            if let Err((code, msg)) =
                                wing_photovault_core::platform::evaluate_ac_power_gate(
                                    &power_check(),
                                )
                            {
                                *stopped_power_ref = Some((code, msg));
                                stop_requested.store(true, Ordering::Release);
                                if let Ok(mut guard) = task_queue.lock() {
                                    guard.clear();
                                }
                                gate_ref.stop();
                            }
                        }
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                };
            let cand = task.cand;
            pb.inc(1);
            match copy_res.status {
                CopyStatus::WouldCopy => {
                    report.would_copy += 1;
                    report.items.push(SyncBackupItemResult {
                        src_storage_id: cand.src_storage_id,
                        rel_path: cand.rel_path,
                        byte_size: cand.byte_size,
                        status: "would_copy".into(),
                        detail: None,
                    });
                }
                CopyStatus::Copied | CopyStatus::SkippedIdentical => {
                    let is_copied = copy_res.status == CopyStatus::Copied;
                    if is_copied {
                        report.copied += 1;
                        report.bytes_copied += copy_res.byte_size;
                    } else {
                        report.skipped_identical += 1;
                    }
                    if !opts.dry_run {
                        pending_journals.push(
                            backup_sync_journal_base(
                                &op_group_id,
                                &cfg.host.id,
                                &cand,
                                &dst_storage.id,
                            )
                            .finish_committed(Some(cand.hash_hex.clone())),
                        );
                        let dst_role = if cand.role == "sidecar" {
                            FileRole::Sidecar
                        } else {
                            FileRole::Backup
                        };
                        pending_db_inputs.push(UpsertFileInput {
                            storage_id: dst_storage.id.clone(),
                            rel_path: cand.rel_path.clone(),
                            file_name: cand.file_name,
                            file_stem: cand.file_stem,
                            ext: cand.ext,
                            byte_size: cand.byte_size,
                            mtime_ns: cand.mtime_ns,
                            ctime_ns: cand.ctime_ns,
                            media_kind: cand.media_kind,
                            format: cand.format,
                            role: dst_role,
                            hash_algo: cand.hash_algo,
                            hash_hex: cand.hash_hex,
                            partial_hash: cand.partial_hash,
                            metadata: None,
                        });
                    }
                    report.items.push(SyncBackupItemResult {
                        src_storage_id: cand.src_storage_id,
                        rel_path: cand.rel_path,
                        byte_size: cand.byte_size,
                        status: if is_copied {
                            "copied".into()
                        } else {
                            "skipped_identical".into()
                        },
                        detail: copy_res.detail,
                    });
                }
                CopyStatus::ConflictDifferentContent => {
                    report.conflicts += 1;
                    if !opts.dry_run {
                        pending_journals.push(
                            backup_sync_journal_base(
                                &op_group_id,
                                &cfg.host.id,
                                &cand,
                                &dst_storage.id,
                            )
                            .finish_failed(None, copy_res.detail.clone()),
                        );
                    }
                    report.items.push(SyncBackupItemResult {
                        src_storage_id: cand.src_storage_id,
                        rel_path: cand.rel_path,
                        byte_size: cand.byte_size,
                        status: "conflict".into(),
                        detail: copy_res.detail,
                    });
                }
                CopyStatus::MissingSource | CopyStatus::Failed => {
                    report.errors += 1;
                    if !opts.dry_run {
                        pending_journals.push(
                            backup_sync_journal_base(
                                &op_group_id,
                                &cfg.host.id,
                                &cand,
                                &dst_storage.id,
                            )
                            .finish_failed(None, copy_res.detail.clone()),
                        );
                    }
                    report.items.push(SyncBackupItemResult {
                        src_storage_id: cand.src_storage_id,
                        rel_path: cand.rel_path,
                        byte_size: cand.byte_size,
                        status: "error".into(),
                        detail: copy_res.detail,
                    });
                }
            }

            if pending_db_inputs.len() >= flush_batch_size
                || pending_journals.len() >= flush_batch_size
            {
                flush_batches(
                    &mut db,
                    scan_run_id,
                    &mut pending_journals,
                    &mut pending_db_inputs,
                    &mut total_db_added,
                    &mut total_db_updated,
                )?;
            }

            let elapsed_s = copy_started.elapsed().as_secs_f64();
            let mbps = if elapsed_s > 0.05 && report.bytes_copied > 0 {
                (report.bytes_copied as f64 / (1024.0 * 1024.0)) / elapsed_s
            } else {
                0.0
            };
            pb.set_message(format!(
                "copied={} ({}, {:.1} MB/s)",
                report.copied + report.would_copy,
                human_bytes(report.bytes_copied),
                mbps
            ));

            if let Some(session) = job_session_ref.as_mut() {
                let done_count = report.copied
                    + report.skipped_identical
                    + report.conflicts
                    + report.errors
                    + report.skipped_source_offline
                    + report.skipped_min_free_gb;
                session.report_progress(JobProgressUpdate {
                    phase: Some(format!("backing_up:{}", dst_storage.id)),
                    progress_done: done_count,
                    progress_total: Some(total),
                    progress_unit: Some("files".to_string()),
                    bytes_done: report.bytes_copied,
                    bytes_total: None,
                    rate_bps: (elapsed_s > 0.05 && report.bytes_copied > 0)
                        .then_some((report.bytes_copied as f64 / elapsed_s) as u64),
                    eta_secs: None,
                    message: None,
                });
                if stopped_ref.is_none() && stopped_power_ref.is_none() {
                    let ctrl = session.poll_control();
                    if ctrl != ControlRequest::None {
                        *stopped_ref = Some(ctrl);
                        stop_requested.store(true, Ordering::Release);
                        if let Ok(mut guard) = task_queue.lock() {
                            guard.clear();
                        }
                        gate_ref.stop();
                    }
                }
            }

            if ac_power_only
                && stopped_ref.is_none()
                && stopped_power_ref.is_none()
                && last_power_ref.elapsed() >= power_check_interval
            {
                *last_power_ref = Instant::now();
                if let Err((code, msg)) =
                    wing_photovault_core::platform::evaluate_ac_power_gate(&power_check())
                {
                    *stopped_power_ref = Some((code, msg));
                    stop_requested.store(true, Ordering::Release);
                    if let Ok(mut guard) = task_queue.lock() {
                        guard.clear();
                    }
                    gate_ref.stop();
                }
            }

            since_cooldown += 1;
            if cooldown_enabled && since_cooldown >= opts.cooldown_every {
                since_cooldown = 0;
                let has_more_tasks = !task_queue
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_empty();
                if !has_more_tasks {
                    gate_ref.stop();
                } else if stopped_ref.is_none() && stopped_power_ref.is_none() {
                    match sleep_interruptible_cooldown(
                        Duration::from_secs(opts.cooldown_secs),
                        None,
                        ac_power_only,
                        last_power_ref,
                        power_check_interval,
                        || {
                            job_session_ref
                                .as_mut()
                                .map_or(ControlRequest::None, |s| s.poll_control_now())
                        },
                        &power_check,
                    ) {
                        CooldownInterrupt::Completed | CooldownInterrupt::DeadlineReached => {
                            gate_ref.grant_permits(opts.cooldown_every);
                        }
                        CooldownInterrupt::Control(ctrl) => {
                            *stopped_ref = Some(ctrl);
                            stop_requested.store(true, Ordering::Release);
                            if let Ok(mut guard) = task_queue.lock() {
                                guard.clear();
                            }
                            gate_ref.stop();
                        }
                        CooldownInterrupt::PowerGateFailed(code, msg) => {
                            *stopped_power_ref = Some((code, msg));
                            stop_requested.store(true, Ordering::Release);
                            if let Ok(mut guard) = task_queue.lock() {
                                guard.clear();
                            }
                            gate_ref.stop();
                        }
                    }
                }
            }
            }
            Ok(())
        })();
        if drain_res.is_err() {
            stop_requested.store(true, Ordering::Release);
            if let Ok(mut guard) = task_queue.lock() {
                guard.clear();
            }
        }
        gate_ref.stop();
        drop(rx);
        drain_res
    });
    pb.finish_and_clear();
    scope_res?;

    if !opts.dry_run {
        flush_batches(
            &mut db,
            scan_run_id,
            &mut pending_journals,
            &mut pending_db_inputs,
            &mut total_db_added,
            &mut total_db_updated,
        )?;
        if let Some(rid) = scan_run_id {
            let _ = db.link_sidecar_files(&dst_storage.id)?;
            let run_status = if stopped_by_power.is_some() {
                "paused_power"
            } else {
                match stopped_by_control {
                    Some(ControlRequest::Pause) => "paused",
                    Some(ControlRequest::Cancel) => "cancelled",
                    _ if report.has_failures() || report.stopped_min_free_gb => "failed",
                    _ => "completed",
                }
            };
            let run_msg = stopped_by_power
                .as_ref()
                .map(|(_, msg)| msg.as_str())
                .or_else(|| stopped_by_control.map(|_| "stopped by job control request"));
            db.finish_scan_run(
                &ScanRunSummary {
                    relocations: Vec::new(),
                    scan_run_id: rid,
                    storage_id: dst_storage.id.clone(),
                    mode: "sync-backup".to_string(),
                    status: run_status.into(),
                    files_scanned: report.candidates,
                    files_added: total_db_added,
                    files_updated: total_db_updated,
                    files_skipped: report.skipped_identical
                        + report.skipped_source_offline
                        + report.skipped_min_free_gb,
                    files_missing: 0,
                    bytes_hashed: report.bytes_copied,
                    error_count: report.errors + report.conflicts,
                    raw_jpeg_merged: 0,
                },
                run_msg,
            )?;
            if total_db_added + total_db_updated > 0 {
                refresh_summaries_with_spinner(&db, opts.quiet);
            }
        }
    }

    report.elapsed_ms = started.elapsed().as_millis();

    if opts.emit_output {
        render_sync_backup_report(&report, format)?;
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
            session.finish_control(ctrl, Some("backup stopped by control request"));
        } else if report.has_failures() || report.stopped_min_free_gb {
            session.finish_failed(
                Some("backup completed with failures or stopped at min_free_gb"),
                Some("BACKUP_INCOMPLETE"),
            );
        } else {
            session.finish_completed(None);
        }
    }

    Ok(report)
}

fn backup_sync_journal_base(
    op_group_id: &str,
    host_id: &str,
    cand: &wing_photovault_db::SyncBackupCandidateRow,
    dst_storage_id: &str,
) -> JournalEntryInput {
    JournalEntryInput::new(op_group_id, JournalOpType::Backup, JournalState::Planned)
        .with_host(host_id)
        .with_asset_id(cand.asset_id)
        .with_file_id(Some(cand.file_id))
        .with_src(
            Some(cand.src_storage_id.clone()),
            Some(cand.rel_path.clone()),
        )
        .with_dst(Some(dst_storage_id.to_string()), Some(cand.rel_path.clone()))
        .with_expected_hash(cand.hash_algo.as_str(), Some(cand.hash_hex.clone()))
        .with_byte_size(cand.byte_size)
}
