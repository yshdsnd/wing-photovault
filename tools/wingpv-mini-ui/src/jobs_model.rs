use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;
use wing_photovault_core::ipc::{
    read_bounded_line_with_timeout, write_json_line_with_timeout, DaemonEvent, DaemonJobSummary,
    DaemonRequest, DaemonResponse, IpcEndpoint, IpcStream, MAX_IPC_LINE_BYTES,
};

use crate::check_model::human_bytes;
use crate::config_model::ConfigDraft;
use crate::runner::build_cli_command;
use crate::ui_common::{COLOR_ERR, COLOR_INFO, COLOR_MUTED, COLOR_OK, COLOR_WARN};

const IPC_CONNECT_TIMEOUT: Duration = Duration::from_millis(200);
const IPC_WRITE_TIMEOUT: Duration = Duration::from_millis(500);
const IPC_READ_TIMEOUT: Duration = Duration::from_millis(500);
const IPC_INITIAL_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(2);
const IPC_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(3);
const POLL_ACTIVE_INTERVAL: Duration = Duration::from_millis(1500);
const POLL_IDLE_INTERVAL: Duration = Duration::from_millis(4000);
const CONFIG_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const MAX_RECENT_TRANSITIONS: usize = 20;
const CLI_JOBS_LIMIT: &str = "50";

#[derive(Debug, Clone, Copy)]
struct IpcSubTimeouts {
    read: Duration,
    initial_snapshot: Duration,
    heartbeat: Duration,
}

impl Default for IpcSubTimeouts {
    fn default() -> Self {
        Self {
            read: IPC_READ_TIMEOUT,
            initial_snapshot: IPC_INITIAL_SNAPSHOT_TIMEOUT,
            heartbeat: IPC_HEARTBEAT_TIMEOUT,
        }
    }
}

struct AssumeFlushedOnDrop(IpcStream);

impl Drop for AssumeFlushedOnDrop {
    fn drop(&mut self) {
        self.0.assume_flushed();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IpcSubExit {
    GenerationChanged,
    RefreshRequested,
    ExternalConfigChanged,
    FallbackToCli,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum MonitorSource {
    #[default]
    Disconnected,
    DaemonIpc {
        endpoint: String,
    },
    CliPolling,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobTransitionEvent {
    pub job_id: String,
    pub op_type: String,
    pub from_state: String,
    pub to_state: String,
    pub message: Option<String>,
    pub error_code: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RecoveryPreviewSummary {
    pub(crate) detected_interrupted: u64,
    pub(crate) recovered_and_queued: u64,
    pub(crate) blocked: u64,
    pub(crate) skipped: u64,
}

#[derive(Debug, Clone, Default)]
pub struct JobsSnapshot {
    pub loading: bool,
    pub source: MonitorSource,
    pub jobs: Vec<DaemonJobSummary>,
    pub error: Option<String>,
    pub last_action: Option<(bool, String)>,
    pub recent_transitions: Vec<JobTransitionEvent>,
    pub external_config_changed: bool,
    pub(crate) recovery_in_progress: bool,
    pub(crate) last_recovery_preview: Option<RecoveryPreviewSummary>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobControlAction {
    Pause,
    Resume,
    Cancel,
}

impl JobControlAction {
    pub(crate) fn as_cli_arg(self) -> &'static str {
        match self {
            Self::Pause => "pause",
            Self::Resume => "resume",
            Self::Cancel => "cancel",
        }
    }

    pub(crate) fn label_ja(self) -> &'static str {
        match self {
            Self::Pause => "一時停止",
            Self::Resume => "再開",
            Self::Cancel => "安全に中断",
        }
    }
}

/// Apply a single [`DaemonEvent`] onto an in-memory job map and pending snapshot buffer.
/// Returns `false` when the daemon signals [`DaemonEvent::Shutdown`].
pub(crate) fn apply_daemon_event(
    map: &mut HashMap<String, DaemonJobSummary>,
    pending_snapshot: &mut Vec<DaemonJobSummary>,
    event: DaemonEvent,
) -> bool {
    match event {
        DaemonEvent::Snapshot {
            chunk_index,
            chunk_count,
            done,
            jobs,
            ..
        } => {
            if chunk_index == 0 {
                pending_snapshot.clear();
            }
            pending_snapshot.extend(jobs);
            if done || chunk_index.saturating_add(1) >= chunk_count {
                map.clear();
                for job in pending_snapshot.drain(..) {
                    map.insert(job.job_id.clone(), job);
                }
            }
            true
        }
        DaemonEvent::Upsert { job, .. } => {
            map.insert(job.job_id.clone(), *job);
            true
        }
        DaemonEvent::Remove { job_id, .. } => {
            map.remove(&job_id);
            true
        }
        DaemonEvent::Heartbeat { .. } => true,
        DaemonEvent::Shutdown { .. } => false,
    }
}

fn is_terminal_state(state: &str) -> bool {
    matches!(
        state,
        "completed" | "failed" | "blocked" | "interrupted" | "cancelled"
    )
}

pub(crate) fn is_attention_state(state: &str) -> bool {
    matches!(state, "failed" | "blocked" | "interrupted")
}

pub(crate) fn is_notifiable_state(state: &str) -> bool {
    state == "completed" || is_attention_state(state)
}

/// Priority-separated, filtered pending notification batch drained by the UI loop.
///
/// Only notifiable states (`completed`, `failed`, `blocked`, `interrupted`) enter this batch —
/// `cancelled` is excluded so user-initiated cancellations can never evict attention alerts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PendingNotificationBatch {
    pub attention: Vec<JobTransitionEvent>,
    pub completed: Vec<JobTransitionEvent>,
    pub overflow_attention: usize,
    pub overflow_completed: usize,
}

impl PendingNotificationBatch {
    pub(crate) fn push(&mut self, ev: JobTransitionEvent) {
        if !is_notifiable_state(&ev.to_state) {
            return;
        }
        if is_attention_state(&ev.to_state) {
            if self.attention.len() < MAX_RECENT_TRANSITIONS {
                self.attention.push(ev);
            } else {
                self.overflow_attention = self.overflow_attention.saturating_add(1);
            }
        } else if self.completed.len() < MAX_RECENT_TRANSITIONS {
            self.completed.push(ev);
        } else {
            self.overflow_completed = self.overflow_completed.saturating_add(1);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.attention.is_empty()
            && self.completed.is_empty()
            && self.overflow_attention == 0
            && self.overflow_completed == 0
    }
}

/// Detect transitions from previously non-terminal states into terminal/attention states.
/// Jobs absent from `prev` (such as on initial snapshot load) never emit false positives.
#[cfg(test)]
pub(crate) fn detect_job_transitions(
    prev: &HashMap<String, String>,
    current: &[DaemonJobSummary],
) -> Vec<JobTransitionEvent> {
    let mut events = Vec::new();
    for job in current {
        let Some(prev_state) = prev.get(&job.job_id) else {
            continue;
        };
        if prev_state != &job.state && !is_terminal_state(prev_state) && is_terminal_state(&job.state)
        {
            events.push(JobTransitionEvent {
                job_id: job.job_id.clone(),
                op_type: job.op_type.clone(),
                from_state: prev_state.clone(),
                to_state: job.state.clone(),
                message: job.message.clone(),
                error_code: job.error_code.clone(),
            });
        }
    }
    events
}

const MAX_NOTIFIED_TERMINAL_ENTRIES: usize = 512;

/// Unique fingerprint for a single terminal/attention event of a job so:
/// - Reconnects or repeated snapshots with the same timestamps never re-notify.
/// - A resumed job that transitions back into the same terminal state (e.g. `blocked` -> `blocked`)
///   between polls with a newer attempt/update timestamp notifies again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TerminalEventKey {
    state: String,
    started_at: Option<i64>,
    finished_at: Option<i64>,
    updated_at: i64,
}

impl TerminalEventKey {
    pub(crate) fn from_job(job: &DaemonJobSummary) -> Self {
        Self {
            state: job.state.clone(),
            started_at: job.started_at,
            finished_at: job.finished_at,
            updated_at: job.updated_at,
        }
    }
}

/// Detect terminal/attention job transitions after initial baseline establishment.
///
/// - Normal transitions (`prev` non-terminal -> terminal) always emit.
/// - Retried transitions where the same job ends up in the same terminal state between polls
///   (different `TerminalEventKey`) also emit (`from_state = "retried"`).
/// - Short-lived jobs that started AND finished between polls (absent from `prev`) emit when
///   their completion/update timestamp is newer than `baseline_ts_ns` (or when `baseline_ts_ns == 0`
///   from an initially empty history).
/// - `notified_terminal` suppresses duplicate notifications across reconnects or repeated snapshots,
///   while clearing a job ID as soon as it re-enters a non-terminal state (e.g. resumed job).
pub(crate) fn detect_job_transitions_with_baseline(
    prev: &HashMap<String, String>,
    notified_terminal: &mut HashMap<String, TerminalEventKey>,
    baseline_ts_ns: i64,
    current: &[DaemonJobSummary],
) -> Vec<JobTransitionEvent> {
    let mut events = Vec::new();
    for job in current {
        if !is_terminal_state(&job.state) {
            notified_terminal.remove(&job.job_id);
            continue;
        }
        let key = TerminalEventKey::from_job(job);
        if notified_terminal.get(&job.job_id) == Some(&key) {
            continue;
        }
        if let Some(prev_state) = prev.get(&job.job_id) {
            let from_state = if prev_state == &job.state {
                "retried".to_string()
            } else {
                prev_state.clone()
            };
            events.push(JobTransitionEvent {
                job_id: job.job_id.clone(),
                op_type: job.op_type.clone(),
                from_state,
                to_state: job.state.clone(),
                message: job.message.clone(),
                error_code: job.error_code.clone(),
            });
            notified_terminal.insert(job.job_id.clone(), key);
        } else {
            let event_ts = job.finished_at.unwrap_or(job.updated_at);
            if baseline_ts_ns > 0 && event_ts > 0 && event_ts <= baseline_ts_ns {
                continue;
            }
            events.push(JobTransitionEvent {
                job_id: job.job_id.clone(),
                op_type: job.op_type.clone(),
                from_state: "new".to_string(),
                to_state: job.state.clone(),
                message: job.message.clone(),
                error_code: job.error_code.clone(),
            });
            notified_terminal.insert(job.job_id.clone(), key);
        }
    }
    if notified_terminal.len() > MAX_NOTIFIED_TERMINAL_ENTRIES {
        let live_ids: std::collections::HashSet<&str> =
            current.iter().map(|j| j.job_id.as_str()).collect();
        notified_terminal.retain(|id, _| live_ids.contains(id.as_str()));
    }
    events
}

/// Compute normalized progress in `0.0..=1.0`, preferring byte progress over item count.
pub(crate) fn compute_progress_fraction(job: &DaemonJobSummary) -> Option<f32> {
    if let Some(total) = job.bytes_total.filter(|&t| t > 0) {
        return Some((job.bytes_done as f64 / total as f64).clamp(0.0, 1.0) as f32);
    }
    if let Some(total) = job.progress_total.filter(|&t| t > 0) {
        return Some((job.progress_done as f64 / total as f64).clamp(0.0, 1.0) as f32);
    }
    None
}

pub(crate) fn format_rate_bps(rate_bps: Option<u64>) -> String {
    match rate_bps {
        Some(bps) if bps > 0 => format!("{}/s", human_bytes(bps)),
        _ => "-".to_string(),
    }
}

pub(crate) fn format_eta_secs(eta_secs: Option<u64>) -> String {
    let Some(secs) = eta_secs else {
        return "-".to_string();
    };
    if secs < 60 {
        format!("{secs}秒")
    } else if secs < 3600 {
        format!("{}分{:02}秒", secs / 60, secs % 60)
    } else {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        format!("{h}時間{m:02}分")
    }
}

pub(crate) fn job_state_label_and_color(
    state: &str,
    pause_reason: Option<&str>,
) -> (&'static str, egui::Color32) {
    match state {
        "running" => ("実行中", COLOR_INFO),
        "pausing" => ("停止中...", COLOR_WARN),
        "cancelling" => ("中断中...", COLOR_WARN),
        "recovering" => ("復旧中", COLOR_INFO),
        "queued" => ("待機中", COLOR_MUTED),
        "paused" => match pause_reason {
            Some("preempted") => ("一時退避 (自動再開待ち)", COLOR_WARN),
            _ => ("一時停止", COLOR_WARN),
        },
        "completed" => ("完了", COLOR_OK),
        "failed" => ("失敗", COLOR_ERR),
        "blocked" => ("保留 (要確認)", COLOR_WARN),
        "interrupted" => ("中断 (要復旧)", COLOR_ERR),
        "cancelled" => ("キャンセル済み", COLOR_MUTED),
        _ => ("不明", COLOR_MUTED),
    }
}

/// Returns `(active, queued, attention)` counts across the given jobs.
pub(crate) fn parse_resume_interrupted_preview(stdout: &str) -> Option<RecoveryPreviewSummary> {
    let v = serde_json::from_str::<serde_json::Value>(stdout).ok()?;
    Some(RecoveryPreviewSummary {
        detected_interrupted: v
            .get("detected_interrupted")
            .and_then(|x| x.as_u64())
            .unwrap_or(0),
        recovered_and_queued: v
            .get("recovered_and_queued")
            .and_then(|x| x.as_u64())
            .unwrap_or(0),
        blocked: v.get("blocked").and_then(|x| x.as_u64()).unwrap_or(0),
        skipped: v.get("skipped").and_then(|x| x.as_u64()).unwrap_or(0),
    })
}

pub(crate) fn format_resume_interrupted_summary(dry_run: bool, stdout: &str) -> String {
    let prefix = if dry_run {
        "復旧プレビュー: "
    } else {
        "中断ジョブ復旧: "
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(stdout) else {
        return format!("{prefix}実行が完了しました。");
    };
    let detected = v
        .get("detected_interrupted")
        .and_then(|x| x.as_u64())
        .unwrap_or(0);
    let queued = v
        .get("recovered_and_queued")
        .and_then(|x| x.as_u64())
        .unwrap_or(0);
    let blocked = v.get("blocked").and_then(|x| x.as_u64()).unwrap_or(0);
    let skipped = v.get("skipped").and_then(|x| x.as_u64()).unwrap_or(0);
    if dry_run {
        format!(
            "{prefix}検出 {detected} 件 / 再開可能 {queued} 件 / 保留 {blocked} 件 / スキップ {skipped} 件"
        )
    } else {
        let dispatch = v
            .get("dispatch_mode")
            .and_then(|x| x.as_str())
            .map(|m| format!(" (dispatch={m})"))
            .unwrap_or_default();
        format!(
            "{prefix}検出 {detected} 件 / 再キュー {queued} 件 / 保留 {blocked} 件 / スキップ {skipped} 件{dispatch}"
        )
    }
}

pub(crate) fn count_job_buckets(jobs: &[DaemonJobSummary]) -> (usize, usize, usize) {
    let mut active = 0usize;
    let mut queued = 0usize;
    let mut attention = 0usize;
    for job in jobs {
        match job.state.as_str() {
            "running" | "pausing" | "cancelling" | "recovering" => active += 1,
            "queued" => queued += 1,
            "failed" | "blocked" | "interrupted" => attention += 1,
            _ => {}
        }
    }
    (active, queued, attention)
}

/// Resolve and canonicalize the catalog DB path matching `wingpv`'s IPC endpoint hashing.
pub(crate) fn canonical_catalog_path_for_ipc(
    config_path: &Path,
    db_path_str: &str,
) -> Option<String> {
    let trimmed = db_path_str.trim();
    if trimmed.is_empty() {
        return None;
    }
    let raw = Path::new(trimmed);
    let candidate = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        let base = config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        base.join(raw)
    };
    let normalized = match std::fs::canonicalize(&candidate) {
        Ok(p) => p,
        Err(_) => {
            if let Some(file_name) = candidate.file_name().filter(|s| !s.is_empty()) {
                let parent = candidate
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
                let norm_parent =
                    std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
                norm_parent.join(file_name)
            } else {
                candidate
            }
        }
    };
    Some(normalized.to_string_lossy().into_owned())
}

fn sort_jobs(jobs: &mut [DaemonJobSummary]) {
    let bucket = |state: &str| -> u8 {
        match state {
            "running" | "pausing" | "cancelling" | "recovering" => 0,
            "queued" | "paused" => 1,
            "blocked" | "interrupted" | "failed" => 2,
            _ => 3,
        }
    };
    jobs.sort_by(|a, b| {
        bucket(&a.state)
            .cmp(&bucket(&b.state))
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| a.job_id.cmp(&b.job_id))
    });
}

#[derive(Clone, PartialEq, Eq)]
struct MonitorTarget {
    bin_path: PathBuf,
    config_path: PathBuf,
    db_path_str: String,
    config_bytes: Vec<u8>,
}

fn check_config_bytes_unchanged(
    shared: &Arc<(Mutex<MonitorInner>, Condvar)>,
    target: &MonitorTarget,
) -> bool {
    #[cfg(test)]
    {
        let (lock, _) = &**shared;
        if let Ok(mut guard) = lock.lock() {
            guard.config_read_invocations += 1;
        }
    }
    #[cfg(not(test))]
    let _ = shared;
    std::fs::read(&target.config_path).is_ok_and(|now| now == target.config_bytes)
}

/// Fail closed unless the config file on disk still matches the loaded snapshot byte-for-byte
/// and resolves to the exact same canonical catalog DB path.
/// Always called off the UI thread and outside the monitor mutex.
fn verify_target_config_matches_disk(
    shared: &Arc<(Mutex<MonitorInner>, Condvar)>,
    target: &MonitorTarget,
    expected_catalog: Option<&str>,
) -> Result<String, String> {
    #[cfg(test)]
    {
        let (lock, _) = &**shared;
        if let Ok(mut guard) = lock.lock() {
            guard.config_read_invocations += 1;
        }
    }
    #[cfg(not(test))]
    let _ = shared;
    let disk_bytes = std::fs::read(&target.config_path).map_err(|e| {
        format!(
            "設定ファイルを読み取れなくなったため操作を中止しました ({e})。設定を再読み込みしてください。"
        )
    })?;
    if disk_bytes != target.config_bytes {
        return Err(
            "設定ファイルが外部で変更されたため操作を中止しました。設定を再読み込みしてください。"
                .to_string(),
        );
    }
    let text = std::str::from_utf8(&disk_bytes)
        .map_err(|e| format!("設定ファイルの UTF-8 デコードに失敗しました: {e}"))?;
    let draft = ConfigDraft::from_toml_str(text)
        .map_err(|e| format!("設定ファイルの再検証に失敗しました: {e}"))?;
    #[cfg(test)]
    {
        let (lock, _) = &**shared;
        if let Ok(mut guard) = lock.lock() {
            guard.canonicalize_invocations += 1;
        }
    }
    let actual_catalog = canonical_catalog_path_for_ipc(&target.config_path, &draft.db_path);
    match (expected_catalog, actual_catalog) {
        (Some(expected), Some(actual)) if expected == actual => Ok(actual),
        (None, Some(actual)) => Ok(actual),
        _ => Err(
            "設定ファイルのカタログ DB パスが監視対象と一致しないため操作を中止しました。設定を再読み込みしてください。"
                .to_string(),
        ),
    }
}

fn mark_external_config_changed(
    shared: &Arc<(Mutex<MonitorInner>, Condvar)>,
    generation: u64,
    action_note: Option<String>,
) {
    let ctx_to_paint = {
        let (lock, cvar) = &**shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.generation != generation {
            return;
        }
        guard.snapshot.external_config_changed = true;
        guard.snapshot.source = MonitorSource::Disconnected;
        guard.snapshot.jobs.clear();
        guard.snapshot.loading = false;
        guard.snapshot.error = None;
        guard.refresh_requested = false;
        if let Some(msg) = action_note {
            guard.snapshot.last_action = Some((false, msg));
        }
        cvar.notify_all();
        guard.ctx.clone()
    };
    if let Some(ctx) = ctx_to_paint {
        ctx.request_repaint();
    }
}

fn resolve_catalog_path_off_lock(
    shared: &Arc<(Mutex<MonitorInner>, Condvar)>,
    generation: u64,
    target: &MonitorTarget,
) -> Option<String> {
    #[cfg(test)]
    {
        let (lock, _) = &**shared;
        if let Ok(mut guard) = lock.lock() {
            guard.canonicalize_invocations += 1;
        }
    }
    let resolved = canonical_catalog_path_for_ipc(&target.config_path, &target.db_path_str);
    let (lock, _) = &**shared;
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if guard.generation == generation {
        guard.resolved_catalog_path = resolved.clone();
    }
    resolved
}

fn send_ipc_rpc(
    endpoint: &IpcEndpoint,
    req: &DaemonRequest,
) -> Result<DaemonResponse, String> {
    let stream = IpcStream::connect_with_timeout(endpoint, IPC_CONNECT_TIMEOUT)
        .map_err(|e| format!("IPC 接続に失敗しました: {e}"))?;
    let mut guarded = AssumeFlushedOnDrop(stream);
    write_json_line_with_timeout(&mut guarded.0, req, IPC_WRITE_TIMEOUT)
        .map_err(|e| format!("IPC 送信に失敗しました: {e}"))?;
    let line = read_bounded_line_with_timeout(
        &mut guarded.0,
        MAX_IPC_LINE_BYTES,
        IPC_READ_TIMEOUT,
    )
    .map_err(|e| format!("IPC 応答の受信に失敗しました: {e}"))?
    .ok_or_else(|| "daemon から空の応答が返されました。".to_string())?;
    serde_json::from_str::<DaemonResponse>(&line)
        .map_err(|e| format!("IPC 応答の JSON 解析に失敗しました: {e}"))
}

#[derive(Default)]
struct MonitorInner {
    generation: u64,
    refresh_requested: bool,
    worker_started: bool,
    target: Option<MonitorTarget>,
    resolved_catalog_path: Option<String>,
    ctx: Option<egui::Context>,
    snapshot: JobsSnapshot,
    prev_states: HashMap<String, String>,
    notified_terminal_states: HashMap<String, TerminalEventKey>,
    baseline_ts_ns: i64,
    states_initialized: bool,
    pending_notifications: PendingNotificationBatch,
    ipc_timeouts: IpcSubTimeouts,
    config_check_interval_override: Option<Duration>,
    #[cfg(test)]
    cli_poll_invocations: u64,
    #[cfg(test)]
    config_read_invocations: u64,
    #[cfg(test)]
    canonicalize_invocations: u64,
}

/// Non-blocking background monitor for `wingpv` jobs.
///
/// Connects to the local `wingpv daemon` IPC endpoint (`DaemonRequest::Subscribe`) when
/// available, and transparently falls back to polling `wingpv jobs --all --format json`
/// when running standalone. Never touches SQLite directly.
pub struct JobsMonitor {
    shared: Arc<(Mutex<MonitorInner>, Condvar)>,
}

impl Default for JobsMonitor {
    fn default() -> Self {
        Self {
            shared: Arc::new((Mutex::new(MonitorInner::default()), Condvar::new())),
        }
    }
}

impl JobsMonitor {
    pub fn snapshot(&self) -> JobsSnapshot {
        let (lock, _) = &*self.shared;
        lock.lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot
            .clone()
    }

    pub fn is_external_config_changed(&self) -> bool {
        let (lock, _) = &*self.shared;
        lock.lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot
            .external_config_changed
    }

    pub fn configure(
        &self,
        bin_path: PathBuf,
        config_path: PathBuf,
        db_path_str: String,
        config_bytes: Vec<u8>,
        ctx: egui::Context,
    ) {
        let (lock, cvar) = &*self.shared;
        let (should_spawn, should_notify) = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let new_target = MonitorTarget {
                bin_path,
                config_path,
                db_path_str,
                config_bytes,
            };
            guard.ctx = Some(ctx);
            let target_changed = guard.target.as_ref() != Some(&new_target);
            if target_changed {
                guard.generation = guard.generation.wrapping_add(1);
                guard.target = Some(new_target);
                guard.resolved_catalog_path = None;
                guard.refresh_requested = true;
                guard.prev_states.clear();
                guard.notified_terminal_states.clear();
                guard.baseline_ts_ns = 0;
                guard.states_initialized = false;
                guard.pending_notifications = PendingNotificationBatch::default();
                guard.snapshot.loading = true;
                guard.snapshot.error = None;
                guard.snapshot.jobs.clear();
                guard.snapshot.recent_transitions.clear();
                guard.snapshot.source = MonitorSource::Disconnected;
                guard.snapshot.external_config_changed = false;
                guard.snapshot.recovery_in_progress = false;
                guard.snapshot.last_recovery_preview = None;
            }
            let spawn = if guard.worker_started {
                false
            } else {
                guard.worker_started = true;
                true
            };
            (spawn, target_changed || spawn)
        };
        if should_notify {
            cvar.notify_all();
        }
        if should_spawn {
            let shared = Arc::clone(&self.shared);
            thread::spawn(move || monitor_loop(shared));
        }
    }

    #[cfg(test)]
    fn set_ipc_timeouts_for_test(&self, timeouts: IpcSubTimeouts) {
        let (lock, _) = &*self.shared;
        lock.lock().unwrap_or_else(|e| e.into_inner()).ipc_timeouts = timeouts;
    }

    #[cfg(test)]
    fn set_config_check_interval_for_test(&self, interval: Duration) {
        let (lock, _) = &*self.shared;
        lock.lock()
            .unwrap_or_else(|e| e.into_inner())
            .config_check_interval_override = Some(interval);
    }

    #[cfg(test)]
    fn cli_poll_count(&self) -> u64 {
        let (lock, _) = &*self.shared;
        lock.lock()
            .unwrap_or_else(|e| e.into_inner())
            .cli_poll_invocations
    }

    #[cfg(test)]
    fn config_read_count(&self) -> u64 {
        let (lock, _) = &*self.shared;
        lock.lock()
            .unwrap_or_else(|e| e.into_inner())
            .config_read_invocations
    }

    #[cfg(test)]
    fn canonicalize_count(&self) -> u64 {
        let (lock, _) = &*self.shared;
        lock.lock()
            .unwrap_or_else(|e| e.into_inner())
            .canonicalize_invocations
    }

    pub fn request_refresh(&self) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut guard) = lock.lock() {
            if guard.snapshot.external_config_changed {
                return;
            }
            guard.refresh_requested = true;
            guard.snapshot.loading = true;
        }
        cvar.notify_all();
    }

    pub fn drain_pending_notifications(&self) -> PendingNotificationBatch {
        let (lock, _) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut guard.pending_notifications)
    }

    pub fn clear(&self) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut guard) = lock.lock() {
            guard.generation = guard.generation.wrapping_add(1);
            guard.target = None;
            guard.resolved_catalog_path = None;
            guard.refresh_requested = false;
            guard.prev_states.clear();
            guard.notified_terminal_states.clear();
            guard.baseline_ts_ns = 0;
            guard.states_initialized = false;
            guard.pending_notifications = PendingNotificationBatch::default();
            guard.snapshot = JobsSnapshot::default();
        }
        cvar.notify_all();
    }

    /// Run `wingpv jobs --resume-interrupted` (optionally `--dry-run`) against the active
    /// catalog. Enforces single-flight per monitor target so rapid clicks cannot overlap or
    /// let an older preview overwrite a newer execution result.
    pub fn resume_interrupted(&self, dry_run: bool, ctx: egui::Context) {
        let (generation, target, cached_catalog) = {
            let (lock, _) = &*self.shared;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if guard.snapshot.recovery_in_progress {
                return;
            }
            let Some(t) = guard.target.clone() else {
                return;
            };
            guard.snapshot.recovery_in_progress = true;
            (guard.generation, t, guard.resolved_catalog_path.clone())
        };
        ctx.request_repaint();

        struct RecoveryInFlightGuard {
            shared: Arc<(Mutex<MonitorInner>, Condvar)>,
            generation: u64,
            ctx: egui::Context,
        }
        impl Drop for RecoveryInFlightGuard {
            fn drop(&mut self) {
                let (lock, cvar) = &*self.shared;
                if let Ok(mut guard) = lock.lock() {
                    if guard.generation == self.generation {
                        guard.snapshot.recovery_in_progress = false;
                    }
                }
                cvar.notify_all();
                self.ctx.request_repaint();
            }
        }

        let shared = Arc::clone(&self.shared);
        let guard_ctx = ctx.clone();
        thread::spawn(move || {
            let _in_flight = RecoveryInFlightGuard {
                shared: Arc::clone(&shared),
                generation,
                ctx: guard_ctx,
            };
            let expected = cached_catalog
                .or_else(|| resolve_catalog_path_off_lock(&shared, generation, &target));
            let (outcome, preview_update) = match verify_target_config_matches_disk(
                &shared,
                &target,
                expected.as_deref(),
            ) {
                Err(err) => {
                    mark_external_config_changed(&shared, generation, Some(err));
                    return;
                }
                Ok(_) => {
                    let mut args = vec![
                        "--config".to_string(),
                        target.config_path.to_string_lossy().into_owned(),
                        "--format".to_string(),
                        "json".to_string(),
                        "jobs".to_string(),
                        "--resume-interrupted".to_string(),
                    ];
                    if dry_run {
                        args.push("--dry-run".to_string());
                    }
                    let work_dir = target
                        .config_path
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty() && p.is_dir());
                    let mut cmd = build_cli_command(&target.bin_path, &args, work_dir);
                    match cmd.output() {
                        Ok(out) if out.status.success() => {
                            let stdout = String::from_utf8_lossy(&out.stdout);
                            let preview = if dry_run {
                                Some(parse_resume_interrupted_preview(&stdout))
                            } else {
                                Some(None)
                            };
                            (
                                (true, format_resume_interrupted_summary(dry_run, &stdout)),
                                preview,
                            )
                        }
                        Ok(out) => {
                            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                            let detail = if stderr.is_empty() {
                                format!("exit={}", out.status)
                            } else {
                                stderr
                            };
                            (
                                (false, format!("中断ジョブ復旧に失敗しました: {detail}")),
                                None,
                            )
                        }
                        Err(e) => (
                            (
                                false,
                                format!("中断ジョブ復旧の呼び出しに失敗しました: {e}"),
                            ),
                            None,
                        ),
                    }
                }
            };
            {
                let (lock, cvar) = &*shared;
                if let Ok(mut guard) = lock.lock() {
                    if guard.generation == generation {
                        guard.snapshot.last_action = Some(outcome);
                        if let Some(preview) = preview_update {
                            guard.snapshot.last_recovery_preview = preview;
                        }
                        guard.refresh_requested = true;
                    }
                }
                cvar.notify_all();
            }
            ctx.request_repaint();
        });
    }

    pub fn send_control(&self, action: JobControlAction, job_id: String, ctx: egui::Context) {
        let (generation, target, cached_catalog) = {
            let (lock, _) = &*self.shared;
            let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let Some(t) = guard.target.clone() else {
                return;
            };
            (guard.generation, t, guard.resolved_catalog_path.clone())
        };
        let shared = Arc::clone(&self.shared);
        thread::spawn(move || {
            let expected = cached_catalog
                .or_else(|| resolve_catalog_path_off_lock(&shared, generation, &target));
            let outcome = match verify_target_config_matches_disk(
                &shared,
                &target,
                expected.as_deref(),
            ) {
                Err(err) => {
                    mark_external_config_changed(&shared, generation, Some(err));
                    return;
                }
                Ok(_) => {
                    let args = vec![
                        "--config".to_string(),
                        target.config_path.to_string_lossy().into_owned(),
                        "--format".to_string(),
                        "json".to_string(),
                        "jobs".to_string(),
                        action.as_cli_arg().to_string(),
                        job_id.clone(),
                    ];
                    let work_dir = target
                        .config_path
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty() && p.is_dir());
                    let mut cmd = build_cli_command(&target.bin_path, &args, work_dir);
                    match cmd.output() {
                        Ok(out) if out.status.success() => {
                            (true, format!("{} を要求しました: {}", action.label_ja(), job_id))
                        }
                        Ok(out) => {
                            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                            let detail = if stderr.is_empty() {
                                format!("exit={}", out.status)
                            } else {
                                stderr
                            };
                            (
                                false,
                                format!("{} に失敗しました ({}): {detail}", action.label_ja(), job_id),
                            )
                        }
                        Err(e) => (
                            false,
                            format!("{} の呼び出しに失敗しました: {e}", action.label_ja()),
                        ),
                    }
                }
            };
            {
                let (lock, cvar) = &*shared;
                if let Ok(mut guard) = lock.lock() {
                    if guard.generation == generation {
                        guard.snapshot.last_action = Some(outcome);
                        guard.refresh_requested = true;
                    }
                }
                cvar.notify_all();
            }
            ctx.request_repaint();
        });
    }

    pub fn start_daemon(&self, ctx: egui::Context) {
        let (generation, target, cached_catalog) = {
            let (lock, _) = &*self.shared;
            let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let Some(t) = guard.target.clone() else {
                return;
            };
            (guard.generation, t, guard.resolved_catalog_path.clone())
        };
        let shared = Arc::clone(&self.shared);
        thread::spawn(move || {
            let expected = cached_catalog
                .or_else(|| resolve_catalog_path_off_lock(&shared, generation, &target));
            let outcome = match verify_target_config_matches_disk(
                &shared,
                &target,
                expected.as_deref(),
            ) {
                Err(err) => {
                    mark_external_config_changed(&shared, generation, Some(err));
                    return;
                }
                Ok(_) => {
                    let mut cmd = Command::new(&target.bin_path);
                    cmd.arg(crate::CLI_PROTOCOL_ARG)
                        .arg("--config")
                        .arg(&target.config_path)
                        .arg("daemon")
                        .arg("run")
                        .env("NO_COLOR", "1")
                        .env("CLICOLOR", "0")
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null());
                    if let Some(dir) = target
                        .config_path
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty() && p.is_dir())
                    {
                        cmd.current_dir(dir);
                    }
                    #[cfg(windows)]
                    {
                        use std::os::windows::process::CommandExt;
                        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                        const DETACHED_PROCESS: u32 = 0x0000_0008;
                        cmd.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
                    }
                    match cmd.spawn() {
                        Ok(_child) => (true, "常駐マネージャーの起動を開始しました。".to_string()),
                        Err(e) => (false, format!("常駐マネージャーの起動に失敗しました: {e}")),
                    }
                }
            };
            let ok = outcome.0;
            {
                let (lock, cvar) = &*shared;
                if let Ok(mut guard) = lock.lock() {
                    if guard.generation == generation {
                        guard.snapshot.last_action = Some(outcome);
                        guard.refresh_requested = true;
                    }
                }
                cvar.notify_all();
            }
            ctx.request_repaint();
            if ok {
                thread::sleep(Duration::from_millis(300));
                {
                    let (lock, cvar) = &*shared;
                    if let Ok(mut guard) = lock.lock() {
                        if guard.generation == generation && !guard.snapshot.external_config_changed
                        {
                            guard.refresh_requested = true;
                        }
                    }
                    cvar.notify_all();
                }
                ctx.request_repaint();
            }
        });
    }

    pub fn stop_daemon(&self, ctx: egui::Context) {
        let (generation, target, cached_catalog) = {
            let (lock, _) = &*self.shared;
            let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let Some(t) = guard.target.clone() else {
                return;
            };
            (guard.generation, t, guard.resolved_catalog_path.clone())
        };
        let shared = Arc::clone(&self.shared);
        thread::spawn(move || {
            let expected = cached_catalog
                .or_else(|| resolve_catalog_path_off_lock(&shared, generation, &target));
            let outcome = match verify_target_config_matches_disk(
                &shared,
                &target,
                expected.as_deref(),
            ) {
                Err(err) => {
                    mark_external_config_changed(&shared, generation, Some(err));
                    return;
                }
                Ok(expected_catalog) => {
                    // Connect directly to the verified catalog's IPC endpoint and confirm
                    // `status.catalog_path` matches before issuing Shutdown (no `--config` TOCTOU).
                    let endpoint = IpcEndpoint::for_catalog_path(&expected_catalog);
                    match send_ipc_rpc(&endpoint, &DaemonRequest::Status) {
                        Err(err) => (false, format!("常駐マネージャーの確認に失敗しました: {err}")),
                        Ok(resp) if !resp.ok => (
                            false,
                            format!(
                                "常駐マネージャーの確認が拒否されました: {}",
                                resp.error.unwrap_or_else(|| "unknown error".to_string())
                            ),
                        ),
                        Ok(resp) => match resp.status {
                            Some(status) if status.catalog_path == expected_catalog => {
                                match send_ipc_rpc(&endpoint, &DaemonRequest::Shutdown) {
                                    Ok(stop_resp) if stop_resp.ok => {
                                        (true, "常駐マネージャーへ停止を要求しました。".to_string())
                                    }
                                    Ok(stop_resp) => (
                                        false,
                                        format!(
                                            "常駐マネージャーの停止が拒否されました: {}",
                                            stop_resp
                                                .error
                                                .unwrap_or_else(|| "unknown error".to_string())
                                        ),
                                    ),
                                    Err(err) => (
                                        false,
                                        format!("常駐マネージャーの停止に失敗しました: {err}"),
                                    ),
                                }
                            }
                            Some(status) => (
                                false,
                                format!(
                                    "停止対象のカタログ不一致のため中止しました (期待={}, 実際={})。",
                                    expected_catalog, status.catalog_path
                                ),
                            ),
                            None => (
                                false,
                                "常駐マネージャーから status 情報が返されなかったため停止を中止しました。"
                                    .to_string(),
                            ),
                        },
                    }
                }
            };
            {
                let (lock, cvar) = &*shared;
                if let Ok(mut guard) = lock.lock() {
                    if guard.generation == generation {
                        guard.snapshot.last_action = Some(outcome);
                        guard.refresh_requested = true;
                    }
                }
                cvar.notify_all();
            }
            ctx.request_repaint();
        });
    }
}

fn update_snapshot_jobs(
    shared: &Arc<(Mutex<MonitorInner>, Condvar)>,
    generation: u64,
    source: MonitorSource,
    mut jobs: Vec<DaemonJobSummary>,
    error: Option<String>,
) -> bool {
    sort_jobs(&mut jobs);
    let ctx_to_paint = {
        let (lock, _) = &**shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.generation != generation {
            return false;
        }
        if error.is_none() {
            if guard.states_initialized {
                let mut notified = std::mem::take(&mut guard.notified_terminal_states);
                let baseline_ts = guard.baseline_ts_ns;
                let transitions = detect_job_transitions_with_baseline(
                    &guard.prev_states,
                    &mut notified,
                    baseline_ts,
                    &jobs,
                );
                guard.notified_terminal_states = notified;
                for ev in transitions {
                    guard.pending_notifications.push(ev.clone());
                    guard.snapshot.recent_transitions.insert(0, ev);
                }
                guard
                    .snapshot
                    .recent_transitions
                    .truncate(MAX_RECENT_TRANSITIONS);
            } else {
                guard.baseline_ts_ns = jobs
                    .iter()
                    .map(|j| j.finished_at.unwrap_or(j.updated_at))
                    .max()
                    .unwrap_or(0);
                guard.notified_terminal_states = jobs
                    .iter()
                    .filter(|j| is_terminal_state(&j.state))
                    .map(|j| (j.job_id.clone(), TerminalEventKey::from_job(j)))
                    .collect();
                guard.states_initialized = true;
            }
            guard.prev_states = jobs
                .iter()
                .map(|j| (j.job_id.clone(), j.state.clone()))
                .collect();
            guard.snapshot.jobs = jobs;
        }
        guard.snapshot.loading = false;
        guard.snapshot.source = source;
        guard.snapshot.error = error;
        guard.ctx.clone()
    };
    if let Some(ctx) = ctx_to_paint {
        ctx.request_repaint();
    }
    true
}

fn poll_jobs_via_cli(target: &MonitorTarget) -> Result<Vec<DaemonJobSummary>, String> {
    if !target.config_path.is_file() {
        return Ok(Vec::new());
    }
    let args = vec![
        "--config".to_string(),
        target.config_path.to_string_lossy().into_owned(),
        "--format".to_string(),
        "json".to_string(),
        "jobs".to_string(),
        "--all".to_string(),
        "--limit".to_string(),
        CLI_JOBS_LIMIT.to_string(),
    ];
    let work_dir = target
        .config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty() && p.is_dir());
    let mut cmd = build_cli_command(&target.bin_path, &args, work_dir);
    let out = cmd
        .output()
        .map_err(|e| format!("wingpv jobs 起動失敗: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("wingpv jobs 終了エラー: {}", out.status)
        } else {
            stderr
        });
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str::<Vec<DaemonJobSummary>>(trimmed)
        .map_err(|e| format!("wingpv jobs JSON 解析失敗: {e}"))
}

fn run_ipc_subscription(
    shared: &Arc<(Mutex<MonitorInner>, Condvar)>,
    generation: u64,
    target: &MonitorTarget,
    endpoint: &IpcEndpoint,
    timeouts: IpcSubTimeouts,
    config_check_interval: Duration,
    last_config_check: &mut Instant,
) -> IpcSubExit {
    let Ok(stream) = IpcStream::connect_with_timeout(endpoint, IPC_CONNECT_TIMEOUT) else {
        return IpcSubExit::FallbackToCli;
    };
    let mut guarded_stream = AssumeFlushedOnDrop(stream);
    if write_json_line_with_timeout(
        &mut guarded_stream.0,
        &DaemonRequest::Subscribe,
        IPC_WRITE_TIMEOUT,
    )
    .is_err()
    {
        return IpcSubExit::FallbackToCli;
    }

    let source = MonitorSource::DaemonIpc {
        endpoint: endpoint.display().to_string(),
    };
    let mut job_map: HashMap<String, DaemonJobSummary> = HashMap::new();
    let mut pending_snapshot: Vec<DaemonJobSummary> = Vec::new();
    let mut initial_snapshot_done = false;
    let mut last_received = Instant::now();

    loop {
        {
            let (lock, _) = &**shared;
            let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if guard.generation != generation {
                return IpcSubExit::GenerationChanged;
            }
            if guard.snapshot.external_config_changed {
                return IpcSubExit::ExternalConfigChanged;
            }
            if guard.refresh_requested {
                return IpcSubExit::RefreshRequested;
            }
        }
        if last_config_check.elapsed() >= config_check_interval {
            *last_config_check = Instant::now();
            if !check_config_bytes_unchanged(shared, target) {
                return IpcSubExit::ExternalConfigChanged;
            }
        }
        match read_bounded_line_with_timeout(
            &mut guarded_stream.0,
            MAX_IPC_LINE_BYTES,
            timeouts.read,
        ) {
            Ok(Some(line)) => {
                let Ok(event) = serde_json::from_str::<DaemonEvent>(&line) else {
                    return IpcSubExit::FallbackToCli;
                };
                last_received = Instant::now();
                let snapshot_completed = match &event {
                    DaemonEvent::Snapshot {
                        chunk_index,
                        chunk_count,
                        done,
                        ..
                    } => *done || chunk_index.saturating_add(1) >= *chunk_count,
                    _ => false,
                };
                let is_heartbeat = matches!(event, DaemonEvent::Heartbeat { .. });
                let is_snapshot = matches!(event, DaemonEvent::Snapshot { .. });
                let keep_going = apply_daemon_event(&mut job_map, &mut pending_snapshot, event);
                if snapshot_completed {
                    initial_snapshot_done = true;
                }
                if snapshot_completed || (initial_snapshot_done && !is_heartbeat && !is_snapshot) {
                    let jobs: Vec<DaemonJobSummary> = job_map.values().cloned().collect();
                    if !update_snapshot_jobs(shared, generation, source.clone(), jobs, None) {
                        return IpcSubExit::GenerationChanged;
                    }
                }
                if !keep_going {
                    return IpcSubExit::FallbackToCli;
                }
            }
            Ok(None) => return IpcSubExit::FallbackToCli,
            Err(e) if e.kind() == ErrorKind::TimedOut || e.kind() == ErrorKind::WouldBlock => {
                {
                    let (lock, _) = &**shared;
                    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.generation != generation {
                        return IpcSubExit::GenerationChanged;
                    }
                    if guard.snapshot.external_config_changed {
                        return IpcSubExit::ExternalConfigChanged;
                    }
                    if guard.refresh_requested {
                        return IpcSubExit::RefreshRequested;
                    }
                }
                let deadline = if initial_snapshot_done {
                    timeouts.heartbeat
                } else {
                    timeouts.initial_snapshot
                };
                if last_received.elapsed() >= deadline {
                    return IpcSubExit::FallbackToCli;
                }
            }
            Err(_) => return IpcSubExit::FallbackToCli,
        }
    }
}

fn wait_until_generation_changes(
    shared: &Arc<(Mutex<MonitorInner>, Condvar)>,
    generation: u64,
) {
    let (lock, cvar) = &**shared;
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    while guard.generation == generation {
        guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
    }
}

fn wait_until_deadline_or_wake(
    shared: &Arc<(Mutex<MonitorInner>, Condvar)>,
    generation: u64,
    wait_dur: Duration,
) {
    let deadline = Instant::now() + wait_dur;
    let (lock, cvar) = &**shared;
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if guard.generation != generation
            || guard.refresh_requested
            || guard.snapshot.external_config_changed
        {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let remain = deadline.saturating_duration_since(now);
        let (next, _) = cvar
            .wait_timeout(guard, remain)
            .unwrap_or_else(|e| e.into_inner());
        guard = next;
    }
}

fn monitor_loop(shared: Arc<(Mutex<MonitorInner>, Condvar)>) {
    let mut last_config_check: Option<(u64, Instant)> = None;
    loop {
        let (
            generation,
            target,
            cached_catalog,
            already_changed,
            ipc_timeouts,
            config_check_interval,
        ) = {
            let (lock, cvar) = &*shared;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            while guard.target.is_none() {
                guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
            guard.refresh_requested = false;
            (
                guard.generation,
                guard.target.clone().unwrap(),
                guard.resolved_catalog_path.clone(),
                guard.snapshot.external_config_changed,
                guard.ipc_timeouts,
                guard
                    .config_check_interval_override
                    .unwrap_or(CONFIG_CHECK_INTERVAL),
            )
        };

        if already_changed {
            wait_until_generation_changes(&shared, generation);
            continue;
        }

        // Resolve canonical catalog path once per generation off the UI thread & mutex.
        let cat_path = match cached_catalog {
            Some(p) => Some(p),
            None => resolve_catalog_path_off_lock(&shared, generation, &target),
        };

        let check_instant = match last_config_check {
            Some((gen, t)) if gen == generation => t,
            _ => {
                // Initial check for this generation (also off-lock).
                if !check_config_bytes_unchanged(&shared, &target) {
                    mark_external_config_changed(&shared, generation, None);
                    wait_until_generation_changes(&shared, generation);
                    continue;
                }
                let now = Instant::now();
                last_config_check = Some((generation, now));
                now
            }
        };
        let mut cur_check = check_instant;

        if cur_check.elapsed() >= config_check_interval {
            cur_check = Instant::now();
            last_config_check = Some((generation, cur_check));
            if !check_config_bytes_unchanged(&shared, &target) {
                mark_external_config_changed(&shared, generation, None);
                wait_until_generation_changes(&shared, generation);
                continue;
            }
        }

        if !target.config_path.is_file() {
            let _ = update_snapshot_jobs(
                &shared,
                generation,
                MonitorSource::Disconnected,
                Vec::new(),
                None,
            );
            wait_until_deadline_or_wake(&shared, generation, POLL_IDLE_INTERVAL);
            continue;
        }

        // Prefer resident daemon Local IPC subscription when available.
        if let Some(ref cat) = cat_path {
            let endpoint = IpcEndpoint::for_catalog_path(cat);
            let exit = run_ipc_subscription(
                &shared,
                generation,
                &target,
                &endpoint,
                ipc_timeouts,
                config_check_interval,
                &mut cur_check,
            );
            last_config_check = Some((generation, cur_check));
            match exit {
                IpcSubExit::GenerationChanged | IpcSubExit::RefreshRequested => continue,
                IpcSubExit::ExternalConfigChanged => {
                    mark_external_config_changed(&shared, generation, None);
                    wait_until_generation_changes(&shared, generation);
                    continue;
                }
                IpcSubExit::FallbackToCli => {}
            }
        }

        // Re-check disk config before CLI polling (already rate-limited by poll interval).
        if cur_check.elapsed() >= config_check_interval {
            cur_check = Instant::now();
            last_config_check = Some((generation, cur_check));
            if !check_config_bytes_unchanged(&shared, &target) {
                mark_external_config_changed(&shared, generation, None);
                wait_until_generation_changes(&shared, generation);
                continue;
            }
        }

        #[cfg(test)]
        {
            let (lock, _) = &*shared;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if guard.generation == generation {
                guard.cli_poll_invocations += 1;
            }
        }

        // Standalone fallback: poll `wingpv jobs --all --format json`.
        let wait_dur = match poll_jobs_via_cli(&target) {
            Ok(jobs) => {
                let (active, queued, _) = count_job_buckets(&jobs);
                let _ = update_snapshot_jobs(
                    &shared,
                    generation,
                    MonitorSource::CliPolling,
                    jobs,
                    None,
                );
                if active > 0 || queued > 0 {
                    POLL_ACTIVE_INTERVAL
                } else {
                    POLL_IDLE_INTERVAL
                }
            }
            Err(err) => {
                let _ = update_snapshot_jobs(
                    &shared,
                    generation,
                    MonitorSource::CliPolling,
                    Vec::new(),
                    Some(err),
                );
                POLL_IDLE_INTERVAL
            }
        };

        wait_until_deadline_or_wake(&shared, generation, wait_dur);
    }
}

#[cfg(test)]
mod tests;
