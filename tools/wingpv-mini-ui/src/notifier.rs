use std::thread;

use crate::jobs_model::JobTransitionEvent;

const MAX_BODY_CHARS: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NotificationPayload {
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
    let label = match ev.to_state.as_str() {
        "completed" => "完了",
        "failed" => "失敗",
        "blocked" => "保留 (要確認)",
        "interrupted" => "中断 (要復旧)",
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
    Some(NotificationPayload { summary, body })
}

/// Emit an OS notification on a detached thread so the UI loop never blocks.
/// Automatically skips in tests, headless environments, CI, or when `WINGPV_NO_NOTIFY` is set.
pub(crate) fn dispatch_job_notification(ev: &JobTransitionEvent, enabled: bool) {
    if should_skip_notifications(enabled) {
        return;
    }
    let Some(payload) = build_job_notification(ev) else {
        return;
    };
    thread::spawn(move || {
        if let Err(err) = notify_rust::Notification::new()
            .appname("WING PhotoVault")
            .summary(&payload.summary)
            .body(&payload.body)
            .show()
        {
            eprintln!("OS 通知の送信に失敗しました: {err}");
        }
    });
}

#[cfg(test)]
mod tests;
