use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use crate::jobs_model::{JobTransitionEvent, PendingNotificationBatch};

const MAX_BODY_CHARS: usize = 200;
const MAX_DISPATCH_QUEUE: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NotificationSeverity {
    Completed,
    Attention,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NotificationPayload {
    pub(crate) severity: NotificationSeverity,
    pub(crate) summary: String,
    pub(crate) body: String,
}

fn is_truthy(val: Option<&str>) -> bool {
    val.map(str::trim).is_some_and(|v| {
        matches!(
            v.to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

pub(crate) fn is_headless_with<F>(get_env: F, is_unix_desktop_check: bool) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    if is_truthy(get_env("CI").as_deref()) || is_truthy(get_env("GITHUB_ACTIONS").as_deref()) {
        return true;
    }
    if is_unix_desktop_check {
        let has_display = get_env("DISPLAY").is_some_and(|v| !v.trim().is_empty());
        let has_wayland = get_env("WAYLAND_DISPLAY").is_some_and(|v| !v.trim().is_empty());
        if !has_display && !has_wayland {
            return true;
        }
    }
    false
}

pub(crate) fn is_headless_environment() -> bool {
    let check_unix_display = cfg!(all(unix, not(target_os = "macos")));
    is_headless_with(|k| std::env::var(k).ok(), check_unix_display)
}

pub(crate) fn should_skip_notifications_with<F>(
    get_env: F,
    is_test: bool,
    enabled: bool,
    check_unix_display: bool,
) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    if !enabled || is_test {
        return true;
    }
    if is_truthy(get_env("WINGPV_NO_NOTIFY").as_deref()) {
        return true;
    }
    is_headless_with(get_env, check_unix_display)
}

fn should_skip_notifications(enabled: bool) -> bool {
    let check_unix_display = cfg!(all(unix, not(target_os = "macos")));
    should_skip_notifications_with(
        |k| std::env::var(k).ok(),
        cfg!(test),
        enabled,
        check_unix_display,
    )
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}...")
    } else {
        collected
    }
}

/// Build an OS notification payload for notable job terminal/attention transitions.
/// Returns `None` for `"cancelled"` (user-initiated) or non-notifiable states.
pub(crate) fn build_job_notification(ev: &JobTransitionEvent) -> Option<NotificationPayload> {
    let (label, severity) = match ev.to_state.as_str() {
        "completed" => ("完了", NotificationSeverity::Completed),
        "failed" => ("失敗", NotificationSeverity::Attention),
        "blocked" => ("保留 (要確認)", NotificationSeverity::Attention),
        "interrupted" => ("中断 (要復旧)", NotificationSeverity::Attention),
        _ => return None,
    };
    let short_id = if ev.job_id.len() > 12 {
        &ev.job_id[..12]
    } else {
        ev.job_id.as_str()
    };
    let summary = format!("WING PhotoVault: ジョブ{label} ({})", ev.op_type);
    let mut parts = vec![format!("{} ({short_id})", ev.op_type)];
    if let Some(code) = ev.error_code.as_deref().filter(|s| !s.trim().is_empty()) {
        parts.push(format!("code={code}"));
    }
    if let Some(msg) = ev.message.as_deref().filter(|s| !s.trim().is_empty()) {
        parts.push(msg.trim().to_string());
    }
    let body = truncate_chars(&parts.join(" — "), MAX_BODY_CHARS);
    Some(NotificationPayload {
        severity,
        summary,
        body,
    })
}

fn build_overflow_notification(
    severity: NotificationSeverity,
    count: usize,
) -> NotificationPayload {
    match severity {
        NotificationSeverity::Attention => NotificationPayload {
            severity,
            summary: format!("WING PhotoVault: 要確認ジョブ (ほか {count} 件)"),
            body: "ジョブ監視画面で失敗・保留・中断の詳細を確認してください。".to_string(),
        },
        NotificationSeverity::Completed => NotificationPayload {
            severity,
            summary: format!("WING PhotoVault: ジョブ完了 ({count} 件)"),
            body: "複数のジョブが完了しました。詳細はジョブ監視画面で確認できます。".to_string(),
        },
    }
}

fn build_coalesced_completed_notification(count: usize, latest_body: &str) -> NotificationPayload {
    let body = truncate_chars(
        &format!("{count} 件のジョブが完了しました（例: {latest_body}）"),
        MAX_BODY_CHARS,
    );
    NotificationPayload {
        severity: NotificationSeverity::Completed,
        summary: format!("WING PhotoVault: ジョブ完了 ({count} 件)"),
        body,
    }
}

type NotifySender = Arc<dyn Fn(NotificationPayload) + Send + Sync>;

#[derive(Default)]
struct DispatcherInner {
    attention_queue: VecDeque<NotificationPayload>,
    completed_queue: VecDeque<NotificationPayload>,
    overflow_attention: usize,
    overflow_completed: usize,
    worker_started: bool,
    closed: bool,
}

impl DispatcherInner {
    fn push_attention(&mut self, payload: NotificationPayload) {
        if self.attention_queue.len() < MAX_DISPATCH_QUEUE {
            self.attention_queue.push_back(payload);
        } else {
            self.overflow_attention = self.overflow_attention.saturating_add(1);
        }
    }

    fn push_completed(&mut self, payload: NotificationPayload) {
        if self.completed_queue.len() < MAX_DISPATCH_QUEUE {
            self.completed_queue.push_back(payload);
        } else {
            self.overflow_completed = self.overflow_completed.saturating_add(1);
        }
    }

    /// Pop the next notification in priority order:
    /// 1. Individual `attention` alerts first (failed / blocked / interrupted).
    /// 2. `overflow_attention` summary if any attention alerts exceeded queue bounds.
    /// 3. `completed` notification — coalescing bursts into a single summary notification.
    fn pop_next(&mut self) -> Option<NotificationPayload> {
        if let Some(att) = self.attention_queue.pop_front() {
            return Some(att);
        }
        if self.overflow_attention > 0 {
            let count = self.overflow_attention;
            self.overflow_attention = 0;
            return Some(build_overflow_notification(
                NotificationSeverity::Attention,
                count,
            ));
        }
        if self.completed_queue.len() == 1 && self.overflow_completed == 0 {
            return self.completed_queue.pop_front();
        }
        if !self.completed_queue.is_empty() || self.overflow_completed > 0 {
            let queued = self.completed_queue.len();
            let total = queued.saturating_add(self.overflow_completed);
            let latest_body = self
                .completed_queue
                .back()
                .map(|p| p.body.clone())
                .unwrap_or_default();
            self.completed_queue.clear();
            self.overflow_completed = 0;
            return if latest_body.is_empty() {
                Some(build_overflow_notification(
                    NotificationSeverity::Completed,
                    total,
                ))
            } else {
                Some(build_coalesced_completed_notification(total, &latest_body))
            };
        }
        None
    }

    fn has_pending(&self) -> bool {
        !self.attention_queue.is_empty()
            || !self.completed_queue.is_empty()
            || self.overflow_attention > 0
            || self.overflow_completed > 0
    }

    fn clear_pending(&mut self) {
        self.attention_queue.clear();
        self.completed_queue.clear();
        self.overflow_attention = 0;
        self.overflow_completed = 0;
    }
}

fn default_os_sender() -> NotifySender {
    Arc::new(|payload: NotificationPayload| {
        if let Err(err) = notify_rust::Notification::new()
            .appname("WING PhotoVault")
            .summary(&payload.summary)
            .body(&payload.body)
            .show()
        {
            eprintln!("OS 通知の送信に失敗しました: {err}");
        }
    })
}

/// Non-blocking bounded notification dispatcher backed by a single fixed worker thread.
///
/// - Never spawns unbounded threads when the OS notification service is slow or hung.
/// - Handles `thread::Builder::spawn` failure gracefully without panicking.
/// - Prioritizes attention alerts (`failed` / `blocked` / `interrupted`) over `completed`,
///   and coalesces completed bursts into summary notifications.
pub(crate) struct NotificationDispatcher {
    shared: Arc<(Mutex<DispatcherInner>, Condvar)>,
    sender: NotifySender,
    bypass_env_skip: bool,
}

impl Default for NotificationDispatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl NotificationDispatcher {
    pub(crate) fn new() -> Self {
        Self {
            shared: Arc::new((Mutex::new(DispatcherInner::default()), Condvar::new())),
            sender: default_os_sender(),
            bypass_env_skip: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_sender(sender: NotifySender) -> Self {
        Self {
            shared: Arc::new((Mutex::new(DispatcherInner::default()), Condvar::new())),
            sender,
            bypass_env_skip: true,
        }
    }

    /// Drop all unsent queued notifications and overflow counters immediately.
    /// An already in-flight delivery finishes, and nothing queued prior will be delivered.
    pub(crate) fn clear_pending(&self) {
        let (lock, _) = &*self.shared;
        if let Ok(mut guard) = lock.lock() {
            guard.clear_pending();
        }
    }

    pub(crate) fn enqueue_batch(&self, batch: PendingNotificationBatch, enabled: bool) {
        if !enabled {
            self.clear_pending();
            return;
        }
        if batch.is_empty() {
            return;
        }
        if !self.bypass_env_skip && should_skip_notifications(enabled) {
            return;
        }

        let should_spawn = {
            let (lock, cvar) = &*self.shared;
            let Ok(mut guard) = lock.lock() else {
                return;
            };
            if guard.closed {
                return;
            }
            for ev in batch.attention {
                if let Some(payload) = build_job_notification(&ev) {
                    if payload.severity == NotificationSeverity::Attention {
                        guard.push_attention(payload);
                    }
                }
            }
            guard.overflow_attention = guard
                .overflow_attention
                .saturating_add(batch.overflow_attention);

            for ev in batch.completed {
                if let Some(payload) = build_job_notification(&ev) {
                    if payload.severity == NotificationSeverity::Completed {
                        guard.push_completed(payload);
                    }
                }
            }
            guard.overflow_completed = guard
                .overflow_completed
                .saturating_add(batch.overflow_completed);

            if !guard.has_pending() {
                return;
            }
            cvar.notify_one();
            if guard.worker_started {
                false
            } else {
                guard.worker_started = true;
                true
            }
        };

        if should_spawn {
            let shared = Arc::clone(&self.shared);
            let sender = Arc::clone(&self.sender);
            if let Err(err) = thread::Builder::new()
                .name("wingpv-notifier".to_string())
                .spawn(move || dispatcher_loop(shared, sender))
            {
                eprintln!("通知ワーカースレッドの起動に失敗しました: {err}");
                let (lock, _) = &*self.shared;
                if let Ok(mut guard) = lock.lock() {
                    guard.worker_started = false;
                }
            }
        }
    }
}

impl Drop for NotificationDispatcher {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut guard) = lock.lock() {
            guard.closed = true;
        }
        cvar.notify_all();
    }
}

fn dispatcher_loop(shared: Arc<(Mutex<DispatcherInner>, Condvar)>, sender: NotifySender) {
    loop {
        let next = {
            let (lock, cvar) = &*shared;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !guard.has_pending() && !guard.closed {
                guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
            if let Some(payload) = guard.pop_next() {
                payload
            } else if guard.closed {
                break;
            } else {
                continue;
            }
        };
        (sender)(next);
    }
}

#[cfg(test)]
mod tests;
