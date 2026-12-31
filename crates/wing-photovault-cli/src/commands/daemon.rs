//! Resident job manager (`wingpv daemon run/status/stop/watch`).
//!
//! Design contract: `docs/development/adr/0013-phase6-job-architecture.md` §1, §4, §5.
//!
//! - Enforces single-instance execution per catalog DB via `SafetyLockDir::try_acquire`
//!   (`LockRequest::new().with_daemon()`).
//! - Reuses `JobDispatcher` for priority/concurrency/device/io_group scheduling and worker launch,
//!   halting all new dispatches/requeues/preemptions immediately once `shutdown` is requested.
//! - Uses low-load `Condvar::wait_timeout` idling (no busy-spin) with immediate `Wake` signaling.
//! - Serves chunked snapshots + live delta events + heartbeats over Local IPC
//!   (`wing_photovault_core::ipc`) with no TCP network listeners and current-user-only ACLs.
//! - Caps total concurrent IPC connections and applies non-blocking read/write deadlines so
//!   stalled or disconnected clients cannot exhaust threads or subscriber slots.
//! - Keeps daemon report memory O(1) by clearing per-tick job ID lists while preserving counters.

mod autostart;

use std::collections::BTreeMap;
use std::io::BufReader;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::Serialize;
use tracing::warn;
use wing_photovault_core::config::Config;
use wing_photovault_core::ipc::{
    chunk_snapshot_events, read_bounded_line, read_bounded_line_with_timeout, wait_for_peer_close,
    write_json_line, write_json_line_with_timeout, DaemonEvent, DaemonJobSummary, DaemonRequest,
    DaemonResponse, DaemonStatus, IpcEndpoint, IpcListener, IpcStream, IPC_PROTOCOL_VERSION,
    MAX_IPC_LINE_BYTES,
};
use wing_photovault_core::safety_lock::{LockRequest, SafetyLockDir};
use wing_photovault_db::JobsDatabase;

use crate::cli::{DaemonArgs, DaemonSubcommand, OutputFormat};
use crate::commands::jobs::{
    canonical_catalog_path_string, resolve_jobs_db_path, run_resume_interrupted, JobDispatcher,
    JobRunReport,
};
use crate::common::print_json;

const MAX_IPC_CONNECTIONS: usize = 64;
const MAX_IPC_SUBSCRIBERS: usize = 32;
const SUBSCRIBER_CHANNEL_CAPACITY: usize = 64;
const SNAPSHOT_LIMIT: usize = 100;
const IPC_READ_TIMEOUT: Duration = Duration::from_secs(5);
const IPC_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const IPC_PEER_CLOSE_TIMEOUT: Duration = Duration::from_millis(250);
const SUBSCRIBER_HEARTBEAT_INTERVAL: Duration = Duration::from_millis(250);
const SUBSCRIBER_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

struct ConnGuard(Arc<AtomicUsize>);

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct SubscriberDrainGuard(Arc<(Mutex<usize>, Condvar)>);

impl SubscriberDrainGuard {
    fn enter(drain: &Arc<(Mutex<usize>, Condvar)>) -> Self {
        let (lock, _) = drain.as_ref();
        let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
        *count += 1;
        Self(Arc::clone(drain))
    }
}

impl Drop for SubscriberDrainGuard {
    fn drop(&mut self) {
        let (lock, cvar) = self.0.as_ref();
        let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
        *count = count.saturating_sub(1);
        if *count == 0 {
            cvar.notify_all();
        }
    }
}

fn wait_for_subscribers_drain(drain: &Arc<(Mutex<usize>, Condvar)>, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    let (lock, cvar) = drain.as_ref();
    let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
    while *count > 0 {
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        let (next, _) = cvar
            .wait_timeout(count, deadline.saturating_duration_since(now))
            .unwrap_or_else(|e| e.into_inner());
        count = next;
    }
    true
}

fn run_subscriber_loop(
    stream: &mut IpcStream,
    hub: &Arc<Mutex<SubscriberHub>>,
    rx: mpsc::Receiver<DaemonEvent>,
    heartbeat_interval: Duration,
    write_timeout: Duration,
) {
    loop {
        match rx.recv_timeout(heartbeat_interval) {
            Ok(evt) => {
                let is_shutdown = matches!(evt, DaemonEvent::Shutdown { .. });
                if write_json_line_with_timeout(stream, &evt, write_timeout).is_err() {
                    break;
                }
                if is_shutdown {
                    wait_for_peer_close(stream, IPC_PEER_CLOSE_TIMEOUT);
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let seq = hub.lock().unwrap_or_else(|e| e.into_inner()).current_seq();
                let hb = DaemonEvent::Heartbeat { seq };
                if write_json_line_with_timeout(stream, &hb, write_timeout).is_err() {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                stream.assume_flushed();
                break;
            }
        }
    }
}

struct SubscriberGuard {
    hub: Arc<Mutex<SubscriberHub>>,
    sub_id: u64,
}

impl Drop for SubscriberGuard {
    fn drop(&mut self) {
        self.hub
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .unsubscribe(self.sub_id);
    }
}

struct SubscriberHub {
    status: DaemonStatus,
    seq: u64,
    next_sub_id: u64,
    snapshot: BTreeMap<String, DaemonJobSummary>,
    subscribers: Vec<(u64, mpsc::SyncSender<DaemonEvent>)>,
}

impl SubscriberHub {
    fn new(status: DaemonStatus) -> Self {
        Self {
            status,
            seq: 0,
            next_sub_id: 1,
            snapshot: BTreeMap::new(),
            subscribers: Vec::new(),
        }
    }

    fn current_status(&self) -> DaemonStatus {
        let mut st = self.status.clone();
        st.subscribers = self.subscribers.len();
        st
    }

    fn current_seq(&self) -> u64 {
        self.seq
    }

    fn snapshot_vec(&self) -> (u64, Vec<DaemonJobSummary>) {
        (self.seq, self.snapshot.values().cloned().collect())
    }

    fn subscriber_count(&self) -> usize {
        self.subscribers.len()
    }

    fn subscribe(
        &mut self,
    ) -> Result<(u64, Vec<DaemonEvent>, mpsc::Receiver<DaemonEvent>), &'static str> {
        if self.subscribers.len() >= MAX_IPC_SUBSCRIBERS {
            return Err("maximum IPC subscriber limit reached");
        }
        let sub_id = self.next_sub_id;
        self.next_sub_id = self.next_sub_id.wrapping_add(1).max(1);
        let (tx, rx) = mpsc::sync_channel(SUBSCRIBER_CHANNEL_CAPACITY);
        let jobs: Vec<DaemonJobSummary> = self.snapshot.values().cloned().collect();
        let initial_chunks = chunk_snapshot_events(self.seq, &jobs, MAX_IPC_LINE_BYTES);
        self.subscribers.push((sub_id, tx));
        self.status.subscribers = self.subscribers.len();
        Ok((sub_id, initial_chunks, rx))
    }

    fn unsubscribe(&mut self, sub_id: u64) {
        self.subscribers.retain(|(id, _)| *id != sub_id);
        self.status.subscribers = self.subscribers.len();
    }

    fn apply_snapshot(
        &mut self,
        next_jobs: BTreeMap<String, DaemonJobSummary>,
        mut next_status: DaemonStatus,
    ) {
        let mut events: Vec<DaemonEvent> = Vec::new();
        for (jid, job) in &next_jobs {
            let compact = job.clone().compact_for_ipc();
            if self.snapshot.get(jid) != Some(&compact) {
                self.seq = self.seq.saturating_add(1);
                events.push(DaemonEvent::Upsert {
                    seq: self.seq,
                    job: Box::new(compact),
                });
            }
        }
        for jid in self.snapshot.keys() {
            if !next_jobs.contains_key(jid) {
                self.seq = self.seq.saturating_add(1);
                events.push(DaemonEvent::Remove {
                    seq: self.seq,
                    job_id: jid.clone(),
                });
            }
        }
        self.snapshot = next_jobs;
        self.broadcast_events(&events);
        next_status.subscribers = self.subscribers.len();
        self.status = next_status;
    }

    fn broadcast_shutdown(&mut self) {
        self.seq = self.seq.saturating_add(1);
        let evt = DaemonEvent::Shutdown { seq: self.seq };
        self.broadcast_events(&[evt]);
        self.subscribers.clear();
        self.status.subscribers = 0;
    }

    fn broadcast_events(&mut self, events: &[DaemonEvent]) {
        if events.is_empty() || self.subscribers.is_empty() {
            return;
        }
        self.subscribers.retain(|(_, tx)| {
            for evt in events {
                if tx.try_send(evt.clone()).is_err() {
                    return false;
                }
            }
            true
        });
    }
}

fn load_job_snapshot(
    jobs_db: &JobsDatabase,
    catalog_path: &str,
    host_id: &str,
) -> Result<BTreeMap<String, DaemonJobSummary>> {
    let summaries = jobs_db.list_recent_job_summaries(catalog_path, host_id, SNAPSHOT_LIMIT)?;
    let mut map = BTreeMap::new();
    for job in summaries {
        map.insert(job.job_id.clone(), job);
    }
    Ok(map)
}

fn notify_wake(wake: &(Mutex<u64>, Condvar)) {
    let (lock, cvar) = wake;
    let mut gen = lock.lock().unwrap_or_else(|e| e.into_inner());
    *gen = gen.wrapping_add(1);
    cvar.notify_all();
}

fn wait_for_wake_or_timeout(
    wake: &(Mutex<u64>, Condvar),
    observed_gen: &mut u64,
    timeout: Duration,
) {
    let (lock, cvar) = wake;
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if *guard != *observed_gen {
        *observed_gen = *guard;
        return;
    }
    let (guard, _) = cvar
        .wait_timeout(guard, timeout)
        .unwrap_or_else(|e| e.into_inner());
    *observed_gen = *guard;
}

fn handle_ipc_connection(
    mut stream: IpcStream,
    hub: Arc<Mutex<SubscriberHub>>,
    shutdown: Arc<AtomicBool>,
    wake: Arc<(Mutex<u64>, Condvar)>,
    active_subscribers: Arc<(Mutex<usize>, Condvar)>,
) {
    let line = match read_bounded_line_with_timeout(
        &mut stream,
        MAX_IPC_LINE_BYTES,
        IPC_READ_TIMEOUT,
    ) {
        Ok(Some(l)) => l,
        Ok(None) => return,
        Err(err) => {
            let _ = write_json_line_with_timeout(
                &mut stream,
                &DaemonResponse::err(err.to_string()),
                IPC_WRITE_TIMEOUT,
            );
            stream.assume_flushed();
            return;
        }
    };
    let req: DaemonRequest = match serde_json::from_str(&line) {
        Ok(r) => r,
        Err(err) => {
            let _ = write_json_line_with_timeout(
                &mut stream,
                &DaemonResponse::err(format!("invalid IPC request: {err}")),
                IPC_WRITE_TIMEOUT,
            );
            wait_for_peer_close(&mut stream, IPC_PEER_CLOSE_TIMEOUT);
            return;
        }
    };

    match req {
        DaemonRequest::Status => {
            let status = hub.lock().unwrap_or_else(|e| e.into_inner()).current_status();
            let _ = write_json_line_with_timeout(
                &mut stream,
                &DaemonResponse::ok_status(status),
                IPC_WRITE_TIMEOUT,
            );
            wait_for_peer_close(&mut stream, IPC_PEER_CLOSE_TIMEOUT);
        }
        DaemonRequest::Snapshot => {
            let (seq, jobs) = hub.lock().unwrap_or_else(|e| e.into_inner()).snapshot_vec();
            let resp = DaemonResponse::ok_snapshot_bounded(seq, &jobs, MAX_IPC_LINE_BYTES);
            let _ = write_json_line_with_timeout(&mut stream, &resp, IPC_WRITE_TIMEOUT);
            wait_for_peer_close(&mut stream, IPC_PEER_CLOSE_TIMEOUT);
        }
        DaemonRequest::Wake => {
            notify_wake(&wake);
            let _ = write_json_line_with_timeout(
                &mut stream,
                &DaemonResponse::ok_empty(),
                IPC_WRITE_TIMEOUT,
            );
            wait_for_peer_close(&mut stream, IPC_PEER_CLOSE_TIMEOUT);
        }
        DaemonRequest::Shutdown => {
            shutdown.store(true, Ordering::Release);
            notify_wake(&wake);
            let _ = write_json_line_with_timeout(
                &mut stream,
                &DaemonResponse::ok_empty(),
                IPC_WRITE_TIMEOUT,
            );
            wait_for_peer_close(&mut stream, IPC_PEER_CLOSE_TIMEOUT);
        }
        DaemonRequest::Subscribe => {
            // Enter the drain counter before acquiring the hub lock so shutdown never exits
            // while a registered subscriber is still delivering DaemonEvent::Shutdown.
            let _drain_guard = SubscriberDrainGuard::enter(&active_subscribers);
            let sub_res = hub.lock().unwrap_or_else(|e| e.into_inner()).subscribe();
            let (sub_id, initial_chunks, rx) = match sub_res {
                Ok(triple) => triple,
                Err(msg) => {
                    let _ = write_json_line_with_timeout(
                        &mut stream,
                        &DaemonResponse::err(msg),
                        IPC_WRITE_TIMEOUT,
                    );
                    wait_for_peer_close(&mut stream, IPC_PEER_CLOSE_TIMEOUT);
                    return;
                }
            };
            // Always release the subscriber slot on any exit path (including initial write error).
            let _sub_guard = SubscriberGuard {
                hub: Arc::clone(&hub),
                sub_id,
            };

            for chunk in &initial_chunks {
                if write_json_line_with_timeout(&mut stream, chunk, IPC_WRITE_TIMEOUT).is_err() {
                    return;
                }
            }

            run_subscriber_loop(
                &mut stream,
                &hub,
                rx,
                SUBSCRIBER_HEARTBEAT_INTERVAL,
                IPC_WRITE_TIMEOUT,
            );
        }
    }
}

fn ipc_roundtrip(endpoint: &IpcEndpoint, req: &DaemonRequest) -> std::io::Result<DaemonResponse> {
    let mut stream = IpcStream::connect(endpoint)?;
    write_json_line(&mut stream, req)?;
    let mut reader = BufReader::new(stream);
    let line = read_bounded_line(&mut reader, MAX_IPC_LINE_BYTES)?.ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "empty IPC response")
    })?;
    serde_json::from_str(&line)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

#[derive(Debug, Clone, Serialize)]
struct DaemonRunOutput {
    endpoint: String,
    pid: u32,
    ticks: u64,
    dispatched: u64,
    preempted: u64,
    requeued: u64,
    blocked: u64,
    elapsed_ms: u128,
}

#[derive(Debug, Clone, Serialize)]
struct DaemonStatusOutput {
    running: bool,
    endpoint: String,
    lock_held: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<DaemonStatus>,
}

#[derive(Debug, Clone, Serialize)]
struct DaemonStopOutput {
    stopped: bool,
    already_stopped: bool,
    endpoint: String,
}

pub(crate) fn cmd_daemon(config_path: &Path, args: &DaemonArgs, format: OutputFormat) -> Result<()> {
    // Allow `daemon autostart status/uninstall` to run even when config is missing or corrupted.
    if let DaemonSubcommand::Autostart(a) = &args.subcommand {
        return autostart::run_daemon_autostart(config_path, a, format);
    }
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    match &args.subcommand {
        DaemonSubcommand::Run {
            interval_ms,
            idle_interval_ms,
            idle_exit_secs,
            resume_interrupted,
        } => cmd_daemon_run(
            config_path,
            &cfg,
            *interval_ms,
            *idle_interval_ms,
            *idle_exit_secs,
            *resume_interrupted,
            format,
        ),
        DaemonSubcommand::Status => cmd_daemon_status(&cfg, format),
        DaemonSubcommand::Stop { timeout_ms } => cmd_daemon_stop(&cfg, *timeout_ms, format),
        DaemonSubcommand::Watch => cmd_daemon_watch(&cfg, format),
        DaemonSubcommand::Autostart(_) => unreachable!("handled before Config::load"),
    }
}

fn cmd_daemon_run(
    config_path: &Path,
    cfg: &Config,
    interval_ms: u64,
    idle_interval_ms: u64,
    idle_exit_secs: u64,
    resume_interrupted: bool,
    format: OutputFormat,
) -> Result<()> {
    if !(50..=5000).contains(&interval_ms) {
        anyhow::bail!("--interval-ms must be between 50 and 5000");
    }
    if !(100..=30000).contains(&idle_interval_ms) {
        anyhow::bail!("--idle-interval-ms must be between 100 and 30000");
    }

    let lock_dir = SafetyLockDir::for_catalog_db(&cfg.general.db_path)?;
    // Fail Closed single-instance guard before opening jobs.db or binding IPC.
    let daemon_guard = lock_dir
        .try_acquire(&LockRequest::new().with_daemon())
        .with_context(|| {
            format!(
                "another wingpv daemon is already running for catalog '{}'",
                cfg.general.db_path.display()
            )
        })?;

    let catalog_path = canonical_catalog_path_string(&cfg.general.db_path);
    let jobs_db_path = resolve_jobs_db_path(cfg);
    let jobs_db = JobsDatabase::open_or_create(&jobs_db_path).with_context(|| {
        format!(
            "failed to open job ledger database '{}'",
            jobs_db_path.display()
        )
    })?;
    if resume_interrupted {
        // Re-queue eligible interrupted jobs with `no_dispatch = true` because this daemon
        // is about to dispatch them on tick 1.
        match run_resume_interrupted(config_path, cfg, &jobs_db_path, false, true) {
            Ok(rec) => {
                tracing::info!(
                    detected = rec.detected_interrupted,
                    requeued = rec.recovered_and_queued,
                    blocked = rec.blocked,
                    skipped = rec.skipped,
                    "daemon startup interrupted job recovery complete"
                );
            }
            Err(err) => {
                warn!(error = %err, "daemon startup interrupted job recovery failed");
            }
        }
    }
    let endpoint = IpcEndpoint::for_catalog_path(&catalog_path);
    let listener = IpcListener::bind(&endpoint)
        .with_context(|| format!("failed to bind Local IPC endpoint '{}'", endpoint.display()))?;

    let started = Instant::now();
    let initial_status = DaemonStatus {
        protocol_version: IPC_PROTOCOL_VERSION,
        pid: std::process::id(),
        catalog_path: catalog_path.clone(),
        host_id: cfg.host.id.clone(),
        endpoint: endpoint.display().to_string(),
        uptime_ms: 0,
        ticks: 0,
        in_flight_workers: 0,
        active_jobs: 0,
        queued_jobs: 0,
        preempted_jobs: 0,
        subscribers: 0,
        idle: true,
    };
    let hub = Arc::new(Mutex::new(SubscriberHub::new(initial_status)));
    let shutdown = Arc::new(AtomicBool::new(false));
    let wake = Arc::new((Mutex::new(0u64), Condvar::new()));
    let active_conns = Arc::new(AtomicUsize::new(0));
    let active_subscribers = Arc::new((Mutex::new(0usize), Condvar::new()));

    // Populate initial snapshot before accepting IPC subscribers.
    if let Ok(initial_jobs) = load_job_snapshot(&jobs_db, &catalog_path, &cfg.host.id) {
        let mut guard = hub.lock().unwrap_or_else(|e| e.into_inner());
        guard.snapshot = initial_jobs;
    }

    let accept_hub = Arc::clone(&hub);
    let accept_shutdown = Arc::clone(&shutdown);
    let accept_wake = Arc::clone(&wake);
    let accept_conns = Arc::clone(&active_conns);
    let accept_subs = Arc::clone(&active_subscribers);
    let accept_thread = thread::Builder::new()
        .name("wingpv-daemon-ipc".to_string())
        .spawn(move || {
            while !accept_shutdown.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok(stream) => {
                        if accept_shutdown.load(Ordering::Acquire) {
                            break;
                        }
                        let prev = accept_conns.fetch_add(1, Ordering::AcqRel);
                        if prev >= MAX_IPC_CONNECTIONS {
                            accept_conns.fetch_sub(1, Ordering::AcqRel);
                            // Drop immediately without writing so Windows `interprocess` does not
                            // mark `needs_flush` and send the handle into its blocking linger pool.
                            drop(stream);
                            continue;
                        }
                        let conn_guard = ConnGuard(Arc::clone(&accept_conns));
                        let h = Arc::clone(&accept_hub);
                        let s = Arc::clone(&accept_shutdown);
                        let w = Arc::clone(&accept_wake);
                        let subs = Arc::clone(&accept_subs);
                        if let Err(err) = thread::Builder::new()
                            .name("wingpv-ipc-conn".to_string())
                            .spawn(move || {
                                let _conn_guard = conn_guard;
                                handle_ipc_connection(stream, h, s, w, subs);
                            })
                        {
                            warn!(error = %err, "failed to spawn IPC connection thread");
                        }
                    }
                    Err(err) => {
                        if accept_shutdown.load(Ordering::Acquire) {
                            break;
                        }
                        warn!(error = %err, "IPC accept error; retrying");
                        thread::sleep(Duration::from_millis(50));
                    }
                }
            }
        })
        .context("failed to spawn daemon IPC listener thread")?;

    let mut dispatcher = JobDispatcher::new(config_path, cfg, jobs_db)?;
    let mut report = JobRunReport::default();
    let mut observed_wake_gen = 0u64;
    let mut idle_since: Option<Instant> = None;
    let mut last_schedule_eval: Option<Instant> = None;

    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }

        if cfg.schedule.enabled
            && !cfg.schedule.tasks.is_empty()
            && last_schedule_eval.is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
        {
            last_schedule_eval = Some(Instant::now());
            if let Some(now_ns) = chrono::Utc::now().timestamp_nanos_opt() {
                match crate::commands::schedule::evaluate_due_schedules(
                    cfg,
                    Some(dispatcher.jobs_db()),
                    now_ns,
                    false,
                ) {
                    Ok(sr) if sr.enqueued > 0 => {
                        tracing::info!(enqueued = sr.enqueued, "enqueued due scheduled tasks");
                    }
                    Ok(_) => {}
                    Err(err) => {
                        warn!(error = %err, "failed to evaluate periodic schedules");
                    }
                }
            }
        }

        let summary = dispatcher.tick_with_stop(&mut report, Some(&shutdown))?;
        report.clear_job_ids();
        let in_flight = dispatcher.in_flight_count();
        let is_idle = summary.is_idle(in_flight);

        let next_status = DaemonStatus {
            protocol_version: IPC_PROTOCOL_VERSION,
            pid: std::process::id(),
            catalog_path: catalog_path.clone(),
            host_id: cfg.host.id.clone(),
            endpoint: endpoint.display().to_string(),
            uptime_ms: started.elapsed().as_millis() as u64,
            ticks: report.ticks,
            in_flight_workers: in_flight,
            active_jobs: summary.active_count,
            queued_jobs: summary.queued_count,
            preempted_jobs: summary.preempted_count,
            subscribers: 0,
            idle: is_idle,
        };
        match load_job_snapshot(dispatcher.jobs_db(), dispatcher.catalog_path(), &cfg.host.id) {
            Ok(next_jobs) => {
                hub.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .apply_snapshot(next_jobs, next_status);
            }
            Err(err) => {
                warn!(error = %err, "failed to refresh daemon job snapshot");
                let mut guard = hub.lock().unwrap_or_else(|e| e.into_inner());
                let mut st = next_status;
                st.subscribers = guard.subscriber_count();
                guard.status = st;
            }
        }

        if shutdown.load(Ordering::Acquire) {
            break;
        }

        let sub_count = hub
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .subscriber_count();
        if is_idle && sub_count == 0 {
            let since = *idle_since.get_or_insert_with(Instant::now);
            if idle_exit_secs > 0 && since.elapsed() >= Duration::from_secs(idle_exit_secs) {
                shutdown.store(true, Ordering::Release);
                break;
            }
        } else {
            idle_since = None;
        }

        let wait_ms = if is_idle {
            idle_interval_ms
        } else {
            interval_ms
        };
        wait_for_wake_or_timeout(&wake, &mut observed_wake_gen, Duration::from_millis(wait_ms));
    }

    // Graceful shutdown: notify subscribers, wake the blocking accept loop, join, and wait workers.
    shutdown.store(true, Ordering::Release);
    hub.lock()
        .unwrap_or_else(|e| e.into_inner())
        .broadcast_shutdown();
    let _ = IpcStream::connect(&endpoint);
    let _ = accept_thread.join();
    let _ = wait_for_subscribers_drain(&active_subscribers, SUBSCRIBER_SHUTDOWN_DRAIN_TIMEOUT);
    dispatcher.wait_all_in_flight(&mut report);
    report.clear_job_ids();
    drop(daemon_guard);

    let output = DaemonRunOutput {
        endpoint: endpoint.display().to_string(),
        pid: std::process::id(),
        ticks: report.ticks,
        dispatched: report.dispatched,
        preempted: report.preempted,
        requeued: report.requeued,
        blocked: report.blocked,
        elapsed_ms: started.elapsed().as_millis(),
    };
    match format {
        OutputFormat::Json => print_json(&output)?,
        OutputFormat::Jsonl => println!("{}", serde_json::to_string(&output)?),
        OutputFormat::Text => {
            println!(
                "daemon stopped pid={} ticks={} dispatched={} preempted={} requeued={} blocked={} elapsed={}ms",
                output.pid,
                output.ticks,
                output.dispatched,
                output.preempted,
                output.requeued,
                output.blocked,
                output.elapsed_ms
            );
        }
    }
    Ok(())
}

fn cmd_daemon_status(cfg: &Config, format: OutputFormat) -> Result<()> {
    let catalog_path = canonical_catalog_path_string(&cfg.general.db_path);
    let endpoint = IpcEndpoint::for_catalog_path(&catalog_path);
    let lock_dir = SafetyLockDir::for_catalog_db(&cfg.general.db_path)?;
    let lock_held = lock_dir.is_daemon_alive().unwrap_or(false);

    let out = match ipc_roundtrip(&endpoint, &DaemonRequest::Status) {
        Ok(resp) if resp.ok => DaemonStatusOutput {
            running: true,
            endpoint: endpoint.display().to_string(),
            lock_held,
            status: resp.status,
        },
        Ok(resp) => {
            anyhow::bail!(
                "daemon returned error: {}",
                resp.error.unwrap_or_else(|| "unknown error".to_string())
            );
        }
        Err(_) => DaemonStatusOutput {
            running: false,
            endpoint: endpoint.display().to_string(),
            lock_held,
            status: None,
        },
    };

    match format {
        OutputFormat::Json => print_json(&out)?,
        OutputFormat::Jsonl => println!("{}", serde_json::to_string(&out)?),
        OutputFormat::Text => {
            if let Some(ref st) = out.status {
                println!(
                    "running=true pid={} idle={} active={} queued={} preempted={} workers={} subscribers={} ticks={} endpoint={}",
                    st.pid,
                    st.idle,
                    st.active_jobs,
                    st.queued_jobs,
                    st.preempted_jobs,
                    st.in_flight_workers,
                    st.subscribers,
                    st.ticks,
                    out.endpoint
                );
            } else {
                println!("running=false lock_held={} endpoint={}", out.lock_held, out.endpoint);
            }
        }
    }
    Ok(())
}

fn cmd_daemon_stop(cfg: &Config, timeout_ms: u64, format: OutputFormat) -> Result<()> {
    let catalog_path = canonical_catalog_path_string(&cfg.general.db_path);
    let endpoint = IpcEndpoint::for_catalog_path(&catalog_path);
    let lock_dir = SafetyLockDir::for_catalog_db(&cfg.general.db_path)?;

    let out = match ipc_roundtrip(&endpoint, &DaemonRequest::Shutdown) {
        Ok(resp) if resp.ok => {
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            while lock_dir.is_daemon_alive().unwrap_or(false) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(50));
            }
            let still_alive = lock_dir.is_daemon_alive().unwrap_or(false);
            DaemonStopOutput {
                stopped: !still_alive,
                already_stopped: false,
                endpoint: endpoint.display().to_string(),
            }
        }
        Ok(resp) => {
            anyhow::bail!(
                "daemon refused shutdown: {}",
                resp.error.unwrap_or_else(|| "unknown error".to_string())
            );
        }
        Err(_) if !lock_dir.is_daemon_alive().unwrap_or(false) => DaemonStopOutput {
            stopped: true,
            already_stopped: true,
            endpoint: endpoint.display().to_string(),
        },
        Err(err) => {
            anyhow::bail!(
                "daemon lock is held but Local IPC '{}' is unreachable: {err}",
                endpoint.display()
            );
        }
    };

    match format {
        OutputFormat::Json => print_json(&out)?,
        OutputFormat::Jsonl => println!("{}", serde_json::to_string(&out)?),
        OutputFormat::Text => {
            if out.already_stopped {
                println!("daemon already stopped (endpoint={})", out.endpoint);
            } else if out.stopped {
                println!("daemon stopped cleanly (endpoint={})", out.endpoint);
            } else {
                println!("daemon shutdown requested; still draining (endpoint={})", out.endpoint);
            }
        }
    }
    Ok(())
}

fn cmd_daemon_watch(cfg: &Config, format: OutputFormat) -> Result<()> {
    let catalog_path = canonical_catalog_path_string(&cfg.general.db_path);
    let endpoint = IpcEndpoint::for_catalog_path(&catalog_path);
    let mut stream = IpcStream::connect(&endpoint).with_context(|| {
        format!(
            "failed to connect to daemon IPC endpoint '{}' (is `wingpv daemon run` running?)",
            endpoint.display()
        )
    })?;
    write_json_line(&mut stream, &DaemonRequest::Subscribe)?;
    let mut reader = BufReader::new(stream);
    let mut saw_shutdown = false;
    while let Some(line) = read_bounded_line(&mut reader, MAX_IPC_LINE_BYTES)? {
        let evt: DaemonEvent = serde_json::from_str(&line)
            .with_context(|| format!("invalid daemon event JSON: {line}"))?;
        match format {
            OutputFormat::Json | OutputFormat::Jsonl => {
                println!("{line}");
            }
            OutputFormat::Text => match &evt {
                DaemonEvent::Snapshot {
                    seq,
                    chunk_index,
                    chunk_count,
                    done,
                    jobs,
                    ..
                } => {
                    println!(
                        "snapshot seq={seq} chunk={}/{} done={done} jobs={}",
                        chunk_index + 1,
                        chunk_count,
                        jobs.len()
                    );
                }
                DaemonEvent::Upsert { seq, job } => {
                    println!(
                        "upsert seq={seq} job_id={} op={} state={} done={}",
                        job.job_id, job.op_type, job.state, job.progress_done
                    );
                }
                DaemonEvent::Remove { seq, job_id } => {
                    println!("remove seq={seq} job_id={job_id}");
                }
                DaemonEvent::Heartbeat { .. } => {}
                DaemonEvent::Shutdown { seq } => {
                    println!("shutdown seq={seq}");
                }
            },
        }
        if matches!(evt, DaemonEvent::Shutdown { .. }) {
            saw_shutdown = true;
            break;
        }
    }
    if !saw_shutdown {
        anyhow::bail!("daemon event stream closed unexpectedly before shutdown");
    }
    Ok(())
}

#[cfg(test)]
mod tests;
