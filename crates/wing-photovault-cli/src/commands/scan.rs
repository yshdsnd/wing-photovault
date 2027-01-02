use crate::cli::*;
use crate::common::*;
use std::io::{self, IsTerminal};
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use tracing::{info, warn};
use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::hashing::hash_file;
use wing_photovault_core::metadata::MetadataSession;
use wing_photovault_core::model::{
    is_sidecar_extension, FileRole, ScanManifestRecord, StorageStatus,
};
use wing_photovault_core::safety_lock::LockMode;
use wing_photovault_core::scanner::{walk_storage_files, DiscoveredFile};
use crate::common::job_session::{
    sleep_interruptible_cooldown, CooldownInterrupt, JobSession, JobSessionSpec,
};
use crate::storage_guard::resolve_expected_volume_id;
use wing_photovault_core::volume::{verify_volume_identity, VolumeCheck};
use wing_photovault_db::{
    ControlRequest, JobPriority, JobProgressUpdate, ReconcileOutcome, ResumePolicy, ScanRunSummary,
    UpsertFileInput,
};

struct PauseGateState {
    paused: bool,
    stopped: bool,
}

pub(crate) struct PauseGate {
    state: Mutex<PauseGateState>,
    cvar: Condvar,
}

impl PauseGate {
    fn new() -> Self {
        Self {
            state: Mutex::new(PauseGateState {
                paused: false,
                stopped: false,
            }),
            cvar: Condvar::new(),
        }
    }

    fn wait_if_paused(&self) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while st.paused && !st.stopped {
            st = self.cvar.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        !st.stopped
    }

    fn pause(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.paused = true;
    }

    fn resume(&self) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.paused = false;
        }
        self.cvar.notify_all();
    }

    fn stop(&self) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.stopped = true;
            st.paused = false;
        }
        self.cvar.notify_all();
    }
}

pub(crate) enum PipelineMsg {
    Unchanged(i64),
    DiscoveryError(String),
    Processed(Box<UpsertFileInput>, u64),
    ProcessError(String),
}

pub(crate) struct ScanOpts<'a> {
    pub(crate) storage_filter: Option<&'a str>,
    pub(crate) full: bool,
    pub(crate) export_jsonl: bool,
    pub(crate) cooldown_every: usize,
    pub(crate) cooldown_secs: u64,
    pub(crate) max_files: Option<usize>,
    pub(crate) max_duration: Option<Duration>,
    pub(crate) ac_power_only: bool,
    pub(crate) quiet: bool,
    pub(crate) format: OutputFormat,
}

pub(crate) fn should_run_reconcile_scan(
    truncated_by_max_files: bool,
    truncated_by_budget: bool,
    deadline_reached: bool,
) -> bool {
    !truncated_by_max_files && !truncated_by_budget && !deadline_reached
}

pub(crate) fn cmd_scan(config_path: &Path, opts: ScanOpts<'_>) -> Result<()> {
    let ScanOpts {
        storage_filter,
        full,
        export_jsonl,
        cooldown_every,
        cooldown_secs,
        max_files,
        max_duration,
        ac_power_only,
        quiet,
        format,
    } = opts;
    let config_bytes = std::fs::read(config_path)?;
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    let allowed_exts = cfg.normalized_extensions();

    let targets: Vec<&StorageConfig> = cfg
        .storages
        .iter()
        .filter(|s| storage_filter.is_none_or(|id| s.id == id))
        .collect();

    if targets.is_empty() {
        anyhow::bail!("no matching storages found in {}", config_path.display());
    }

    let declared_resources = JobSessionSpec::declare_resources(
        LockMode::Shared,
        targets.iter().map(|s| (s.id.clone(), LockMode::Exclusive)),
    );
    let initial_storage_locks = if storage_filter.is_some() {
        vec![(targets[0].id.clone(), LockMode::Exclusive)]
    } else {
        Vec::new()
    };
    let args_json = if !export_jsonl {
        let mut argv = vec!["scan".to_string()];
        let mut safe = true;
        if let Some(t) = storage_filter {
            if t.starts_with('-') {
                safe = false;
            } else {
                argv.push(t.to_string());
            }
        }
        if full {
            argv.push("--full".to_string());
        }
        if cooldown_every > 0 {
            argv.push(format!("--cooldown-every={cooldown_every}"));
        }
        if cooldown_secs > 0 {
            argv.push(format!("--cooldown-secs={cooldown_secs}"));
        }
        if let Some(n) = max_files {
            argv.push(format!("--max-files={n}"));
        }
        if let Some(dur) = max_duration {
            argv.push(format!("--max-duration={}s", dur.as_secs().max(1)));
        }
        if ac_power_only {
            argv.push("--ac-power-only".to_string());
        }
        if safe {
            super::jobs::build_resumable_args_json("scan", argv)
        } else {
            None
        }
    } else {
        None
    }
    .unwrap_or_else(|| {
        serde_json::json!({
            "storage": storage_filter,
            "full": full,
            "export_jsonl": export_jsonl,
            "max_files": max_files,
        })
        .to_string()
    });
    let deadline = max_duration
        .map(|d| {
            Instant::now().checked_add(d).ok_or_else(|| {
                anyhow::anyhow!("invalid --max-duration: duration overflows system clock")
            })
        })
        .transpose()?;

    let (mut job_session, db) = JobSession::start(
        &cfg,
        JobSessionSpec {
            op_type: "scan".to_string(),
            op_group_id: None,
            args_json,
            priority: JobPriority::Low,
            resume_policy: ResumePolicy::Auto,
            catalog_lock: LockMode::Shared,
            initial_storage_locks,
            declared_resources,
            progress_unit: "files".to_string(),
        },
    )?;

    if ac_power_only {
        if let Err((code, msg)) = wing_photovault_core::platform::evaluate_ac_power_gate(
            &wing_photovault_core::platform::detect_ac_power_state(),
        ) {
            drop(db);
            job_session.finish_blocked(Some(&msg), Some(code));
            anyhow::bail!("{msg}");
        }
    }

    let mut last_power_check = Instant::now();
    let mut stopped_by_power: Option<(&'static str, String)> = None;
    let mut budget_exhausted = false;

    let mut summaries = Vec::new();
    let mode = if full || !cfg.scan.incremental {
        "full"
    } else {
        "incremental"
    };
    let total_targets = targets.len();
    let stderr_is_tty = io::stderr().is_terminal();
    let mut stopped_by_control: Option<ControlRequest> = None;

    for (target_idx, storage) in targets.into_iter().enumerate() {
        let ctrl = job_session.poll_control_now();
        if ctrl != ControlRequest::None {
            stopped_by_control = Some(ctrl);
            break;
        }
        if deadline.is_some_and(|dl| Instant::now() >= dl) {
            budget_exhausted = true;
            break;
        }
        if ac_power_only && last_power_check.elapsed() >= Duration::from_secs(10) {
            last_power_check = Instant::now();
            if let Err((code, msg)) = wing_photovault_core::platform::evaluate_ac_power_gate(
                &wing_photovault_core::platform::detect_ac_power_state(),
            ) {
                stopped_by_power = Some((code, msg));
                break;
            }
        }
        // For multi-storage scans, lock one storage at a time so scanning HDD never blocks
        // concurrent imports to NVMe.
        let _storage_lock = if storage_filter.is_none() {
            match job_session.acquire_storage_lock(&storage.id, LockMode::Exclusive) {
                Ok(g) => Some(g),
                Err(err) => {
                    drop(db);
                    job_session.finish_blocked(Some(&err.to_string()), Some("LOCK_BUSY"));
                    return Err(err);
                }
            }
        } else {
            None
        };

        let storage_pos = target_idx + 1;
        if !quiet {
            eprintln!(
                "[scan {storage_pos}/{total_targets}] {} ({}) 接続確認中...",
                storage.id,
                storage.root.display()
            );
        }
        if !storage.root.exists() {
            if !quiet {
                eprintln!(
                    "[scan {storage_pos}/{total_targets}] {} 未接続のためスキップ (offline)",
                    storage.id
                );
            }
            warn!(
                storage_id = %storage.id,
                root = %storage.root.display(),
                "storage root is offline/inaccessible; skipping without marking files missing"
            );
            db.upsert_storage(storage, &cfg.host.id, StorageStatus::Offline)?;
            continue;
        }

        let expected_vid = resolve_expected_volume_id(&db, storage);
        match verify_volume_identity(&storage.root, expected_vid.as_deref()) {
            VolumeCheck::Matched(_) => {}
            VolumeCheck::Unconstrained { detected } => {
                if let Some(vid) = detected {
                    db.upsert_storage(storage, &cfg.host.id, StorageStatus::Online)?;
                    db.register_storage_volume_id(&storage.id, &vid)?;
                }
            }
            VolumeCheck::MissingMarker { expected } => {
                warn!(
                    storage_id = %storage.id,
                    root = %storage.root.display(),
                    expected_volume_id = %expected,
                    "volume_id marker missing on removable storage (Fail Closed); skipping without marking files missing"
                );
                db.upsert_storage(storage, &cfg.host.id, StorageStatus::Offline)?;
                continue;
            }
            VolumeCheck::Mismatch { expected, found } => {
                warn!(
                    storage_id = %storage.id,
                    root = %storage.root.display(),
                    expected_volume_id = %expected,
                    found_volume_id = %found,
                    "wrong removable volume mounted (Fail Closed); skipping without marking files missing"
                );
                db.upsert_storage(storage, &cfg.host.id, StorageStatus::Offline)?;
                continue;
            }
        }

        db.upsert_storage(storage, &cfg.host.id, StorageStatus::Online)?;
        let scan_run_id = db.start_scan_run(&storage.id, mode)?;
        let started = Instant::now();

        let existing = if mode == "incremental" {
            Some(db.load_scan_index(&storage.id)?)
        } else {
            None
        };
        if !quiet {
            let registered = match &existing {
                Some(index) => index.registered_count(),
                None => db.scan_file_count(&storage.id)?,
            };
            eprintln!(
                "[scan {storage_pos}/{total_targets}] {} 走査開始 (既登録: {} 件, mode={mode})",
                storage.id,
                registered
            );
        }

        let mut summary = ScanRunSummary {
            scan_run_id,
            storage_id: storage.id.clone(),
            mode: mode.to_string(),
            status: "completed".to_string(),
            ..Default::default()
        };

        let workers = cfg.performance.workers_for_storage(storage);
        let cooldown_enabled = cooldown_every > 0 && cooldown_secs > 0;
        let base_batch = cfg.performance.db_batch_size.max(1);
        let batch_size = if cooldown_enabled {
            base_batch.min(cooldown_every)
        } else {
            base_batch
        };
        let role = storage.tier.default_file_role();

        // Bound the pipeline queues independently of the incremental scan index.
        // When thermal cooldown is active, keep work queue tight so HDD I/O pauses immediately.
        let work_cap = if cooldown_enabled {
            (workers * 2).max(2)
        } else {
            batch_size.clamp(64, 1024).max(workers * 4)
        };
        let done_cap = batch_size.clamp(64, 1024).max(workers * 4);

        let scan_pb = if quiet {
            ProgressBar::hidden()
        } else {
            let pb = ProgressBar::with_draw_target(None, ProgressDrawTarget::stderr());
            pb.set_style(
                ProgressStyle::with_template(
                    "{spinner:.cyan} [{prefix}] {pos} processed ({msg}) {elapsed_precise}",
                )
                .unwrap(),
            );
            pb.set_prefix(storage.id.clone());
            pb.set_message("scanning...");
            pb.enable_steady_tick(Duration::from_millis(120));
            pb
        };

        let bytes_counter = AtomicU64::new(0);
        let discovered_counter = AtomicU64::new(0);
        let truncated_by_max_files = AtomicBool::new(false);
        let truncated_by_budget = AtomicBool::new(false);
        let walker_done = AtomicBool::new(false);
        let in_flight = AtomicUsize::new(0);
        let pending_results = AtomicUsize::new(0);
        let gate = PauseGate::new();
        let proc_started = Instant::now();
        let meta_session = MetadataSession::new(cfg.exif.clone());

        let pipeline_result: Result<()> = thread::scope(|scope| {
            let (work_tx, work_rx) = mpsc::sync_channel::<DiscoveredFile>(work_cap);
            let (done_tx, done_rx) = mpsc::sync_channel::<PipelineMsg>(done_cap);
            let work_rx = Arc::new(Mutex::new(work_rx));

            // Stage 1: Streaming directory walker (never buffers whole catalog in a Vec)
            let done_tx_walker = done_tx.clone();
            let allowed_exts_ref = &allowed_exts;
            let gate_ref = &gate;
            let discovered_ref = &discovered_counter;
            let truncated_ref = &truncated_by_max_files;
            let budget_walker_ref = &truncated_by_budget;
            let walker_done_ref = &walker_done;
            let in_flight_ref = &in_flight;
            let pending_results_ref = &pending_results;

            scope.spawn(move || {
                let mut queued_for_processing: usize = 0;
                walk_storage_files(storage, allowed_exts_ref, cfg.scan.follow_symlinks, |ev| {
                    if !gate_ref.wait_if_paused() {
                        return ControlFlow::Break(());
                    }
                    if deadline.is_some_and(|dl| Instant::now() >= dl) {
                        budget_walker_ref.store(true, Ordering::Release);
                        return ControlFlow::Break(());
                    }
                    match ev {
                        Err(err) => {
                            pending_results_ref.fetch_add(1, Ordering::AcqRel);
                            if done_tx_walker.send(PipelineMsg::DiscoveryError(err)).is_err() {
                                pending_results_ref.fetch_sub(1, Ordering::AcqRel);
                                return ControlFlow::Break(());
                            }
                        }
                        Ok(f) => {
                            if let Some(id) = existing.as_ref().and_then(|index| {
                                index.unchanged_id(&f.rel_path, f.byte_size, f.mtime_ns)
                            }) {
                                discovered_ref.fetch_add(1, Ordering::Relaxed);
                                pending_results_ref.fetch_add(1, Ordering::AcqRel);
                                if done_tx_walker.send(PipelineMsg::Unchanged(id)).is_err() {
                                    pending_results_ref.fetch_sub(1, Ordering::AcqRel);
                                    return ControlFlow::Break(());
                                }
                                return ControlFlow::Continue(());
                            }

                            if let Some(limit) = max_files {
                                if queued_for_processing >= limit {
                                    truncated_ref.store(true, Ordering::Release);
                                    return ControlFlow::Break(());
                                }
                            }

                            queued_for_processing += 1;
                            discovered_ref.fetch_add(1, Ordering::Relaxed);
                            in_flight_ref.fetch_add(1, Ordering::AcqRel);
                            if work_tx.send(f).is_err() {
                                in_flight_ref.fetch_sub(1, Ordering::AcqRel);
                                return ControlFlow::Break(());
                            }
                        }
                    }
                    ControlFlow::Continue(())
                });
                walker_done_ref.store(true, Ordering::Release);
                drop(work_tx);
                drop(done_tx_walker);
            });

            // Stage 2: Device-concurrency-controlled Hash + EXIF workers
            let meta_ref = &meta_session;
            let bytes_ref = &bytes_counter;
            let pb_ref = &scan_pb;

            for _ in 0..workers {
                let rx_clone = Arc::clone(&work_rx);
                let tx_clone = done_tx.clone();
                let hash_algo = cfg.hash.algorithm;
                let partial_hash_enabled = cfg.hash.partial_hash_enabled;

                scope.spawn(move || loop {
                    if !gate_ref.wait_if_paused() {
                        break;
                    }
                    let next_file = {
                        let rx_guard = rx_clone.lock().unwrap_or_else(|e| e.into_inner());
                        rx_guard.recv().ok()
                    };
                    let Some(f) = next_file else {
                        break;
                    };
                    if !gate_ref.wait_if_paused() {
                        in_flight_ref.fetch_sub(1, Ordering::AcqRel);
                        break;
                    }

                    let msg = match hash_file(&f.abs_path, hash_algo, partial_hash_enabled) {
                        Ok(hash) => {
                            let is_sidecar = is_sidecar_extension(&f.ext);
                            let meta = if is_sidecar {
                                None
                            } else {
                                meta_ref.extract(&f.abs_path, &f.ext)
                            };
                            let file_role = if is_sidecar { FileRole::Sidecar } else { role };
                            let done_bytes =
                                bytes_ref.fetch_add(hash.bytes_read, Ordering::Relaxed)
                                    + hash.bytes_read;
                            pb_ref.inc(1);
                            let secs = proc_started.elapsed().as_secs_f64().max(0.001);
                            let mb_s = (done_bytes as f64 / 1_000_000.0) / secs;
                            pb_ref.set_message(format!(
                                "{}, {:.1} MB/s",
                                human_bytes(done_bytes),
                                mb_s
                            ));
                            let input = UpsertFileInput {
                                storage_id: storage.id.clone(),
                                rel_path: f.rel_path,
                                file_name: f.file_name,
                                file_stem: f.file_stem,
                                ext: f.ext,
                                byte_size: f.byte_size,
                                mtime_ns: f.mtime_ns,
                                ctime_ns: f.ctime_ns,
                                media_kind: f.media_kind,
                                format: f.format,
                                role: file_role,
                                hash_algo: hash.algorithm,
                                hash_hex: hash.hash_hex,
                                partial_hash: hash.partial_hash,
                                metadata: meta,
                            };
                            PipelineMsg::Processed(Box::new(input), hash.bytes_read)
                        }
                        Err(err) => PipelineMsg::ProcessError(err.to_string()),
                    };

                    pending_results_ref.fetch_add(1, Ordering::AcqRel);
                    let send_ok = tx_clone.send(msg).is_ok();
                    if !send_ok {
                        pending_results_ref.fetch_sub(1, Ordering::AcqRel);
                    }
                    in_flight_ref.fetch_sub(1, Ordering::AcqRel);
                    if !send_ok {
                        break;
                    }
                });
            }

            // Drop parent handles so channels close cleanly if workers/consumer exit early
            drop(work_rx);
            drop(done_tx);

            // Stage 3: Batched SQLite writer, JSONL exporter, and HDD cooldown controller
            let mut unchanged_batch: Vec<i64> = Vec::with_capacity(batch_size.max(5_000));
            let unchanged_batch_cap = batch_size.max(5_000);
            let mut batch_inputs: Vec<UpsertFileInput> = Vec::with_capacity(batch_size);
            let mut processed_since_cooldown: usize = 0;
            let mut processed_total: u64 = 0;
            let mut last_progress_emit = Instant::now();
            let emit_plain_progress = !quiet && !stderr_is_tty;
            let job_session_ref = &mut job_session;
            let stopped_ref = &mut stopped_by_control;
            let stopped_power_ref = &mut stopped_by_power;
            let budget_flag_ref = &truncated_by_budget;
            let last_power_ref = &mut last_power_check;

            let drain_res: Result<()> = (|| {
                loop {
                    let msg = match done_rx.recv_timeout(Duration::from_millis(500)) {
                        Ok(msg) => msg,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            let ctrl = job_session_ref.poll_control();
                            if ctrl != ControlRequest::None {
                                *stopped_ref = Some(ctrl);
                                gate_ref.stop();
                                break;
                            }
                            if deadline.is_some_and(|dl| Instant::now() >= dl) {
                                budget_flag_ref.store(true, Ordering::Release);
                                gate_ref.stop();
                                break;
                            }
                            if ac_power_only && last_power_ref.elapsed() >= Duration::from_secs(10)
                            {
                                *last_power_ref = Instant::now();
                                if let Err((code, msg)) =
                                    wing_photovault_core::platform::evaluate_ac_power_gate(
                                        &wing_photovault_core::platform::detect_ac_power_state(),
                                    )
                                {
                                    *stopped_power_ref = Some((code, msg));
                                    gate_ref.stop();
                                    break;
                                }
                            }
                            continue;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };
                    pending_results_ref.fetch_sub(1, Ordering::AcqRel);
                    match msg {
                        PipelineMsg::DiscoveryError(err) => {
                            summary.error_count += 1;
                            warn!(storage_id = %storage.id, error = %err, "discovery error");
                        }
                        PipelineMsg::Unchanged(file_id) => {
                            summary.files_skipped += 1;
                            unchanged_batch.push(file_id);
                            if unchanged_batch.len() >= unchanged_batch_cap {
                                db.touch_unchanged_files(&unchanged_batch, scan_run_id)?;
                                unchanged_batch.clear();
                            }
                        }
                        PipelineMsg::ProcessError(err) => {
                            summary.error_count += 1;
                            processed_total += 1;
                            processed_since_cooldown += 1;
                            warn!(storage_id = %storage.id, error = %err, "file processing error");
                        }
                        PipelineMsg::Processed(input_box, bytes) => {
                            let input = *input_box;
                            summary.bytes_hashed += bytes;
                            if export_jsonl {
                                let rec = ScanManifestRecord {
                                    storage_id: input.storage_id.clone(),
                                    rel_path: input.rel_path.clone(),
                                    file_name: input.file_name.clone(),
                                    file_stem: input.file_stem.clone(),
                                    ext: input.ext.clone(),
                                    byte_size: input.byte_size,
                                    mtime_ns: input.mtime_ns,
                                    ctime_ns: input.ctime_ns,
                                    media_kind: input.media_kind,
                                    format: input.format.clone(),
                                    hash_algo: input.hash_algo,
                                    hash_hex: input.hash_hex.clone(),
                                    partial_hash: input.partial_hash.clone(),
                                    metadata: input.metadata.clone(),
                                };
                                println!("{}", serde_json::to_string(&rec)?);
                            }
                            batch_inputs.push(input);
                            processed_total += 1;
                            processed_since_cooldown += 1;

                            if batch_inputs.len() >= batch_size {
                                let report = db.upsert_scanned_batch(&batch_inputs, scan_run_id)?;
                                summary.files_added += report.added;
                                summary.files_updated += report.updated;
                                batch_inputs.clear();
                            }
                        }
                    }

                    if emit_plain_progress && last_progress_emit.elapsed() >= Duration::from_secs(2)
                    {
                        last_progress_emit = Instant::now();
                        let seen = discovered_counter.load(Ordering::Relaxed);
                        let done_bytes = bytes_counter.load(Ordering::Relaxed);
                        let secs = proc_started.elapsed().as_secs_f64().max(0.001);
                        let mb_s = (done_bytes as f64 / 1_000_000.0) / secs;
                        eprintln!(
                            "[scan {storage_pos}/{total_targets}] {}: 走査 {} 件 (未変更スキップ: {} / 新規・更新処理: {} / ハッシュ済: {}, {:.1} MB/s)",
                            storage.id,
                            seen,
                            summary.files_skipped,
                            processed_total,
                            human_bytes(done_bytes),
                            mb_s
                        );
                    }

                    let done_bytes_now = bytes_counter.load(Ordering::Relaxed);
                    let secs_now = proc_started.elapsed().as_secs_f64();
                    let rate_bps = (secs_now > 0.05 && done_bytes_now > 0)
                        .then_some((done_bytes_now as f64 / secs_now) as u64);
                    job_session_ref.report_progress(JobProgressUpdate {
                        phase: Some(format!("scanning:{}", storage.id)),
                        progress_done: summary.files_skipped + processed_total,
                        progress_total: None,
                        progress_unit: Some("files".to_string()),
                        bytes_done: summary.bytes_hashed,
                        bytes_total: None,
                        rate_bps,
                        eta_secs: None,
                        message: None,
                    });

                    let ctrl = job_session_ref.poll_control();
                    if ctrl != ControlRequest::None {
                        *stopped_ref = Some(ctrl);
                        gate_ref.stop();
                        break;
                    }

                    if deadline.is_some_and(|dl| Instant::now() >= dl) {
                        budget_flag_ref.store(true, Ordering::Release);
                        gate_ref.stop();
                        break;
                    }

                    if ac_power_only && last_power_ref.elapsed() >= Duration::from_secs(10) {
                        *last_power_ref = Instant::now();
                        if let Err((code, msg)) =
                            wing_photovault_core::platform::evaluate_ac_power_gate(
                                &wing_photovault_core::platform::detect_ac_power_state(),
                            )
                        {
                            *stopped_power_ref = Some((code, msg));
                            gate_ref.stop();
                            break;
                        }
                    }

                    if cooldown_enabled && processed_since_cooldown >= cooldown_every {
                        if !batch_inputs.is_empty() {
                            let report = db.upsert_scanned_batch(&batch_inputs, scan_run_id)?;
                            summary.files_added += report.added;
                            summary.files_updated += report.updated;
                            batch_inputs.clear();
                        }
                        if !unchanged_batch.is_empty() {
                            db.touch_unchanged_files(&unchanged_batch, scan_run_id)?;
                            unchanged_batch.clear();
                        }
                        processed_since_cooldown = 0;

                        let more_pending = !walker_done_ref.load(Ordering::Acquire)
                            || in_flight_ref.load(Ordering::Acquire) > 0
                            || pending_results_ref.load(Ordering::Acquire) > 0;
                        if more_pending {
                            if let Some(dl) = deadline {
                                let now = Instant::now();
                                if now >= dl || dl.saturating_duration_since(now) <= Duration::from_secs(cooldown_secs) {
                                    budget_flag_ref.store(true, Ordering::Release);
                                    gate_ref.stop();
                                    break;
                                }
                            }
                            gate_ref.pause();
                            pb_ref.set_message(format!(
                                "cooling down {}s ({} done)",
                                cooldown_secs,
                                human_bytes(summary.bytes_hashed)
                            ));
                            info!(
                                storage_id = %storage.id,
                                processed = processed_total,
                                cooldown_secs,
                                "batch committed; pausing pipeline for cooldown"
                            );
                            match sleep_interruptible_cooldown(
                                Duration::from_secs(cooldown_secs),
                                deadline,
                                ac_power_only,
                                last_power_ref,
                                Duration::from_secs(10),
                                || job_session_ref.poll_control_now(),
                                wing_photovault_core::platform::detect_ac_power_state,
                            ) {
                                CooldownInterrupt::Completed => gate_ref.resume(),
                                CooldownInterrupt::Control(ctrl) => {
                                    *stopped_ref = Some(ctrl);
                                    gate_ref.stop();
                                    break;
                                }
                                CooldownInterrupt::DeadlineReached => {
                                    budget_flag_ref.store(true, Ordering::Release);
                                    gate_ref.stop();
                                    break;
                                }
                                CooldownInterrupt::PowerGateFailed(code, msg) => {
                                    *stopped_power_ref = Some((code, msg));
                                    gate_ref.stop();
                                    break;
                                }
                            }
                        }
                    }
                }

                if !unchanged_batch.is_empty() {
                    db.touch_unchanged_files(&unchanged_batch, scan_run_id)?;
                }
                if !batch_inputs.is_empty() {
                    let report = db.upsert_scanned_batch(&batch_inputs, scan_run_id)?;
                    summary.files_added += report.added;
                    summary.files_updated += report.updated;
                }
                Ok(())
            })();

            if drain_res.is_err() {
                gate_ref.stop();
            }
            drop(done_rx);
            drain_res
        });

        scan_pb.finish_and_clear();
        pipeline_result?;
        summary.files_scanned = discovered_counter.load(Ordering::Relaxed);
        job_session.force_report_progress(JobProgressUpdate {
            phase: Some(format!("scanning:{}", storage.id)),
            progress_done: summary.files_scanned,
            progress_total: None,
            progress_unit: Some("files".to_string()),
            bytes_done: summary.bytes_hashed,
            bytes_total: None,
            rate_bps: None,
            eta_secs: None,
            message: None,
        });

        // Re-check control requests, AC power, and deadline after the pipeline drains so an
        // empty/slow share walk or trailing DB flush never falls through into `reconcile_scan`.
        if stopped_by_control.is_none() {
            let ctrl = job_session.poll_control_now();
            if ctrl != ControlRequest::None {
                stopped_by_control = Some(ctrl);
            }
        }
        if let Some(ctrl) = stopped_by_control {
            // Safety invariant: never run reconcile_scan / mark unseen files missing on pause/cancel.
            summary.status = match ctrl {
                ControlRequest::Pause => "paused".into(),
                ControlRequest::Cancel => "cancelled".into(),
                ControlRequest::None => "failed".into(),
            };
            db.finish_scan_run(&summary, Some("stopped by job control request"))?;
            summaries.push(summary);
            break;
        }

        if stopped_by_power.is_none() && ac_power_only {
            if let Err((code, msg)) = wing_photovault_core::platform::evaluate_ac_power_gate(
                &wing_photovault_core::platform::detect_ac_power_state(),
            ) {
                stopped_by_power = Some((code, msg));
            }
        }
        if let Some((_, ref msg)) = stopped_by_power {
            // Safety invariant: never run reconcile_scan / mark unseen files missing on power pause.
            summary.status = "paused_power".into();
            db.finish_scan_run(&summary, Some(msg))?;
            summaries.push(summary);
            break;
        }

        if summary.error_count != 0 {
            summary.status = "failed".into();
            db.finish_scan_run(&summary, Some("incomplete discovery; missing sweep skipped"))?;
            summaries.push(summary);
            continue;
        }
        let deadline_reached = deadline.is_some_and(|dl| Instant::now() >= dl);
        if deadline_reached {
            truncated_by_budget.store(true, Ordering::Release);
        }
        let hit_budget = truncated_by_budget.load(Ordering::Acquire);
        if hit_budget {
            budget_exhausted = true;
        }
        if should_run_reconcile_scan(
            truncated_by_max_files.load(Ordering::Acquire),
            hit_budget,
            deadline_reached,
        ) {
            use wing_photovault_db::{IdentityRequirement, StoragePolicy};
            anyhow::ensure!(
                std::fs::read(config_path)? == config_bytes,
                "configuration changed during scan"
            );
            let live = db.verify_live_for_operation(
                &storage.id,
                &cfg.host.id,
                StoragePolicy::ReadSource,
                IdentityRequirement::AllowUnregistered,
                storage.sealed,
                false,
            )?;
            anyhow::ensure!(
                live.root_path.as_ref() == Some(&storage.root),
                "mount changed during scan"
            );
            let mut reconcile_since_cooldown: usize = 0;
            let mut last_reconcile_emit = Instant::now();
            let outcome = db.reconcile_scan_with_control(
                &storage.id,
                &cfg.host.id,
                scan_run_id,
                &storage.root,
                |cached_done, cached_total| {
                    job_session.report_progress(JobProgressUpdate {
                        phase: Some(format!("indexing:{}", storage.id)),
                        progress_done: cached_done,
                        progress_total: Some(cached_total),
                        progress_unit: Some("files".to_string()),
                        bytes_done: summary.bytes_hashed,
                        bytes_total: None,
                        rate_bps: None,
                        eta_secs: None,
                        message: None,
                    });
                    if !quiet
                        && !stderr_is_tty
                        && last_reconcile_emit.elapsed() >= Duration::from_secs(2)
                    {
                        last_reconcile_emit = Instant::now();
                        eprintln!(
                            "[scan {storage_pos}/{total_targets}] {}: ファイル識別キャッシュ {cached_done}/{cached_total} 件",
                            storage.id
                        );
                    }
                    let ctrl = if cached_done == cached_total {
                        job_session.poll_control_now()
                    } else {
                        job_session.poll_control()
                    };
                    if ctrl != ControlRequest::None {
                        stopped_by_control = Some(ctrl);
                        return ControlFlow::Break(());
                    }
                    if deadline.is_some_and(|dl| Instant::now() >= dl) {
                        truncated_by_budget.store(true, Ordering::Release);
                        budget_exhausted = true;
                        return ControlFlow::Break(());
                    }
                    if ac_power_only && last_power_check.elapsed() >= Duration::from_secs(10) {
                        last_power_check = Instant::now();
                        if let Err((code, msg)) =
                            wing_photovault_core::platform::evaluate_ac_power_gate(
                                &wing_photovault_core::platform::detect_ac_power_state(),
                            )
                        {
                            stopped_by_power = Some((code, msg));
                            return ControlFlow::Break(());
                        }
                    }
                    if cooldown_enabled && cached_done > 0 && cached_done < cached_total {
                        reconcile_since_cooldown += 1;
                        if reconcile_since_cooldown >= cooldown_every {
                            reconcile_since_cooldown = 0;
                            if let Some(dl) = deadline {
                                let now = Instant::now();
                                if now >= dl
                                    || dl.saturating_duration_since(now)
                                        <= Duration::from_secs(cooldown_secs)
                                {
                                    truncated_by_budget.store(true, Ordering::Release);
                                    budget_exhausted = true;
                                    return ControlFlow::Break(());
                                }
                            }
                            match sleep_interruptible_cooldown(
                                Duration::from_secs(cooldown_secs),
                                deadline,
                                ac_power_only,
                                &mut last_power_check,
                                Duration::from_secs(10),
                                || job_session.poll_control_now(),
                                wing_photovault_core::platform::detect_ac_power_state,
                            ) {
                                CooldownInterrupt::Completed => {}
                                CooldownInterrupt::Control(ctrl) => {
                                    stopped_by_control = Some(ctrl);
                                    return ControlFlow::Break(());
                                }
                                CooldownInterrupt::DeadlineReached => {
                                    truncated_by_budget.store(true, Ordering::Release);
                                    budget_exhausted = true;
                                    return ControlFlow::Break(());
                                }
                                CooldownInterrupt::PowerGateFailed(code, msg) => {
                                    stopped_by_power = Some((code, msg));
                                    return ControlFlow::Break(());
                                }
                            }
                        }
                    }
                    ControlFlow::Continue(())
                },
            )?;
            match outcome {
                ReconcileOutcome::Completed {
                    files_missing,
                    relocations,
                } => {
                    summary.files_missing = files_missing;
                    summary.relocations = relocations;
                    let moved = summary.relocations.iter().filter(|r| r.reconciled).count() as u64;
                    summary.files_added = summary.files_added.saturating_sub(moved);
                    summary.files_updated += moved;
                    job_session.force_report_progress(JobProgressUpdate {
                        phase: Some(format!("scanning:{}", storage.id)),
                        progress_done: summary.files_scanned,
                        progress_total: None,
                        progress_unit: Some("files".to_string()),
                        bytes_done: summary.bytes_hashed,
                        bytes_total: None,
                        rate_bps: None,
                        eta_secs: None,
                        message: None,
                    });
                }
                ReconcileOutcome::Interrupted => {
                    // Safety invariant: never run sweep / pair / sidecar link on interrupted reconcile.
                    if let Some(ctrl) = stopped_by_control {
                        summary.status = match ctrl {
                            ControlRequest::Pause => "paused".into(),
                            ControlRequest::Cancel => "cancelled".into(),
                            ControlRequest::None => "failed".into(),
                        };
                        db.finish_scan_run(&summary, Some("stopped by job control request"))?;
                        summaries.push(summary);
                        break;
                    }
                    if let Some((_, ref msg)) = stopped_by_power {
                        summary.status = "paused_power".into();
                        db.finish_scan_run(&summary, Some(msg))?;
                        summaries.push(summary);
                        break;
                    }
                    budget_exhausted = true;
                    db.finish_scan_run(
                        &summary,
                        Some("truncated by --max-duration; missing sweep skipped"),
                    )?;
                    summaries.push(summary);
                    break;
                }
            }
        }
        let needs_post_sweep =
            mode == "full" || summary.files_added > 0 || summary.files_updated > 0;
        // Losing a duplicate can turn an ambiguous group into a unique pair.
        let pair_report = if needs_post_sweep || summary.files_missing > 0 {
            db.pair_raw_jpeg_assets(&storage.id)?
        } else {
            Default::default()
        };
        let sidecar_report = if needs_post_sweep {
            let rep = db.link_sidecar_files(&storage.id)?;
            for c in &rep.conflicts {
                warn!(
                    storage_id = %c.storage_id,
                    file_id = c.file_id,
                    rel_path = %c.rel_path,
                    candidate_asset_id = c.candidate_asset_id,
                    existing_asset_ids = ?c.existing_asset_ids,
                    "deferred sidecar link due to cross-copy parent asset conflict"
                );
            }
            rep
        } else {
            Default::default()
        };
        summary.raw_jpeg_merged = pair_report.pairs_merged;
        let finish_msg = hit_budget.then_some("truncated by --max-duration; missing sweep skipped");
        db.finish_scan_run(&summary, finish_msg)?;

        if !quiet {
            eprintln!(
                "[scan {storage_pos}/{total_targets}] {} 完了 ({:.1}s): 走査 {} / 追加 {} / 更新 {} / スキップ {} / missing {}",
                storage.id,
                started.elapsed().as_secs_f64(),
                summary.files_scanned,
                summary.files_added,
                summary.files_updated,
                summary.files_skipped,
                summary.files_missing
            );
        }

        info!(
            storage_id = %storage.id,
            elapsed_ms = started.elapsed().as_millis(),
            scanned = summary.files_scanned,
            added = summary.files_added,
            updated = summary.files_updated,
            skipped = summary.files_skipped,
            missing = summary.files_missing,
            raw_jpeg_merged = summary.raw_jpeg_merged,
            sidecars_linked = sidecar_report.linked,
            "scan completed"
        );
        summaries.push(summary);
        if budget_exhausted {
            break;
        }
    }

    if !export_jsonl
        && summaries
            .iter()
            .any(|s| s.files_added + s.files_updated + s.files_missing + s.raw_jpeg_merged > 0)
    {
        refresh_summaries_with_spinner(&db, quiet);
    }

    if !export_jsonl {
        match format {
            OutputFormat::Json => crate::common::print_json(&summaries)?,
            OutputFormat::Jsonl => {
                crate::common::print_json_lines(&summaries)?;
            }
            OutputFormat::Text => {
                for s in &summaries {
                    for item in &s.relocations {
                        println!("[{}] {} -> {} ({})", if item.reconciled {"reconciled"} else {"candidate"}, item.old_path,item.new_path,item.evidence);
                    }
                    println!(
                        "[{}] mode={} scanned={} added={} updated={} skipped={} missing={} paired={} hashed={} errors={}",
                        s.storage_id,
                        s.mode,
                        s.files_scanned,
                        s.files_added,
                        s.files_updated,
                        s.files_skipped,
                        s.files_missing,
                        s.raw_jpeg_merged,
                        human_bytes(s.bytes_hashed),
                        s.error_count,
                    );
                }
            }
        }
    }

    // Close the writable SQLite catalog connection before releasing Catalog(Shared).
    drop(db);

    if let Some((code, msg)) = stopped_by_power {
        job_session.finish_blocked(Some(&msg), Some(code));
        anyhow::bail!("{msg}");
    }
    if let Some(ctrl) = stopped_by_control {
        job_session.finish_control(ctrl, Some("scan stopped by control request"));
        return Ok(());
    }
    if summaries.iter().all(|s| s.error_count == 0) {
        let msg = budget_exhausted
            .then_some("scan stopped cleanly at --max-duration budget (missing sweep skipped)");
        job_session.finish_completed(msg);
        Ok(())
    } else {
        job_session.finish_failed(Some("incomplete scan"), Some("SCAN_ERRORS"));
        anyhow::bail!("incomplete scan");
    }
}

#[cfg(test)]
mod tests;
