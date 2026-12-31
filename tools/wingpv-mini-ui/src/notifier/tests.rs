use std::collections::HashMap;

use super::*;

fn env_fn<'a>(map: &'a HashMap<&'a str, &'a str>) -> impl Fn(&str) -> Option<String> + 'a {
    move |key| map.get(key).map(|v| (*v).to_string())
}

#[test]
fn should_skip_notifications_respects_flags_ci_test_and_headless_unix() {
    let empty = HashMap::new();
    assert!(!should_skip_notifications_with(env_fn(&empty), false, true, false));
    assert!(should_skip_notifications_with(env_fn(&empty), false, false, false));
    assert!(should_skip_notifications_with(env_fn(&empty), true, true, false));
    // Non-macOS Unix without DISPLAY/WAYLAND_DISPLAY skips automatically.
    assert!(should_skip_notifications_with(env_fn(&empty), false, true, true));

    let with_display = HashMap::from([("DISPLAY", ":0")]);
    assert!(!should_skip_notifications_with(
        env_fn(&with_display),
        false,
        true,
        true
    ));

    let with_wayland = HashMap::from([("WAYLAND_DISPLAY", "wayland-0")]);
    assert!(!should_skip_notifications_with(
        env_fn(&with_wayland),
        false,
        true,
        true
    ));

    for key in ["CI", "GITHUB_ACTIONS", "WINGPV_NO_NOTIFY"] {
        let m = HashMap::from([(key, "true"), ("DISPLAY", ":0")]);
        assert!(
            should_skip_notifications_with(env_fn(&m), false, true, true),
            "expected skip when {key}=true"
        );
    }

    let zero_opt = HashMap::from([("WINGPV_NO_NOTIFY", "0")]);
    assert!(!should_skip_notifications_with(
        env_fn(&zero_opt),
        false,
        true,
        false
    ));
}

#[test]
fn build_job_notification_covers_notable_states_and_skips_cancelled() {
    let ev = |to_state: &str, code: Option<&str>, msg: Option<&str>| JobTransitionEvent {
        job_id: "0195aaaa-bbbb-7ccc-8ddd-eeeeeeeeeeee".to_string(),
        op_type: "backup".to_string(),
        from_state: "running".to_string(),
        to_state: to_state.to_string(),
        message: msg.map(str::to_string),
        error_code: code.map(str::to_string),
    };

    let done = build_job_notification(&ev("completed", None, None)).unwrap();
    assert!(done.summary.contains("完了"));
    assert!(done.body.contains("0195aaaa-bbb"));

    let fail = build_job_notification(&ev("failed", Some("OFFLINE"), Some("disk removed"))).unwrap();
    assert!(fail.summary.contains("失敗"));
    assert!(fail.body.contains("code=OFFLINE"));
    assert!(fail.body.contains("disk removed"));

    assert!(build_job_notification(&ev("blocked", Some("LOCK_BUSY"), None)).is_some());
    assert!(build_job_notification(&ev("interrupted", None, None)).is_some());
    assert!(build_job_notification(&ev("cancelled", None, None)).is_none());

    // Long messages are safely truncated on char boundaries.
    let long_msg = "あ".repeat(300);
    let truncated = build_job_notification(&ev("failed", None, Some(&long_msg))).unwrap();
    assert!(truncated.body.ends_with("..."));
    assert!(truncated.body.chars().count() <= MAX_BODY_CHARS + 3);
}
