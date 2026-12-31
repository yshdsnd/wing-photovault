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

#[test]
fn dispatcher_uses_single_worker_coalesces_completed_bursts_and_prioritizes_attention() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
    let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
    let gate_rx = Arc::new(Mutex::new(gate_rx));
    let delivered = Arc::new(Mutex::new(Vec::<NotificationPayload>::new()));
    let delivered_cb = Arc::clone(&delivered);
    let active_workers = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let active_cb = Arc::clone(&active_workers);
    let max_cb = Arc::clone(&max_active);
    let first_blocked = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let first_cb = Arc::clone(&first_blocked);

    let sender: NotifySender = Arc::new(move |payload| {
        let cur = active_cb.fetch_add(1, Ordering::SeqCst) + 1;
        max_cb.fetch_max(cur, Ordering::SeqCst);
        if first_cb.swap(false, Ordering::SeqCst) {
            let _ = started_tx.send(());
            let _ = gate_rx.lock().unwrap().recv_timeout(Duration::from_secs(3));
        }
        delivered_cb.lock().unwrap().push(payload);
        active_cb.fetch_sub(1, Ordering::SeqCst);
    });

    let dispatcher = NotificationDispatcher::with_sender(sender);
    let make_ev = |id: &str, to_state: &str| JobTransitionEvent {
        job_id: id.to_string(),
        op_type: "scan".to_string(),
        from_state: "new".to_string(),
        to_state: to_state.to_string(),
        message: None,
        error_code: None,
    };

    // First completed event blocks the single worker at the gate.
    let mut first = PendingNotificationBatch::default();
    first.push(make_ev("c0", "completed"));
    dispatcher.enqueue_batch(first, true);
    started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("worker started first notification");

    // Flood 25 completed + 2 failed + 10 cancelled while worker is blocked — must return immediately.
    let t0 = Instant::now();
    let mut burst = PendingNotificationBatch::default();
    for i in 1..=25 {
        burst.push(make_ev(&format!("c{i}"), "completed"));
    }
    burst.push(make_ev("f1", "failed"));
    burst.push(make_ev("f2", "blocked"));
    for i in 1..=10 {
        burst.push(make_ev(&format!("x{i}"), "cancelled"));
    }
    dispatcher.enqueue_batch(burst, true);
    assert!(
        t0.elapsed() < Duration::from_millis(200),
        "enqueue_batch must not block UI thread"
    );

    // Release gate and wait until all queued notifications are delivered.
    let _ = gate_tx.send(());
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if delivered.lock().unwrap().len() >= 4 {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    drop(dispatcher);

    let got = delivered.lock().unwrap().clone();
    assert_eq!(max_active.load(Ordering::SeqCst), 1, "must use at most 1 worker");
    // 0: initial c0, 1: f1 (Attention prioritized), 2: f2 (Attention prioritized), 3: coalesced completed (25)
    assert_eq!(got.len(), 4, "got={got:?}");
    assert_eq!(got[0].severity, NotificationSeverity::Completed);
    assert_eq!(got[1].severity, NotificationSeverity::Attention);
    assert!(got[1].body.contains("f1"));
    assert_eq!(got[2].severity, NotificationSeverity::Attention);
    assert!(got[2].body.contains("f2"));
    assert_eq!(got[3].severity, NotificationSeverity::Completed);
    assert!(got[3].summary.contains("25 件"), "summary={}", got[3].summary);
}

#[test]
fn disabling_notifications_clears_queued_items_and_overflow() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
    let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
    let gate_rx = Arc::new(Mutex::new(gate_rx));
    let delivered = Arc::new(Mutex::new(Vec::<String>::new()));
    let delivered_cb = Arc::clone(&delivered);
    let first_blocked = Arc::new(AtomicBool::new(true));
    let first_cb = Arc::clone(&first_blocked);

    let sender: NotifySender = Arc::new(move |payload| {
        if first_cb.swap(false, Ordering::SeqCst) {
            let _ = started_tx.send(());
            let _ = gate_rx.lock().unwrap().recv_timeout(Duration::from_secs(3));
        }
        delivered_cb.lock().unwrap().push(payload.body);
    });

    let dispatcher = NotificationDispatcher::with_sender(sender);
    let make_fail = |id: &str| JobTransitionEvent {
        job_id: id.to_string(),
        op_type: "backup".to_string(),
        from_state: "running".to_string(),
        to_state: "failed".to_string(),
        message: None,
        error_code: None,
    };

    let mut batch = PendingNotificationBatch::default();
    batch.push(make_fail("fail-1"));
    batch.push(make_fail("fail-2"));
    dispatcher.enqueue_batch(batch, true);

    started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("first notification started");

    // Turn notifications off while fail-1 is in-flight and fail-2 is waiting in queue.
    dispatcher.enqueue_batch(PendingNotificationBatch::default(), false);
    let _ = gate_tx.send(());
    thread::sleep(Duration::from_millis(120));
    drop(dispatcher);

    let got = delivered.lock().unwrap().clone();
    assert_eq!(got.len(), 1, "only in-flight fail-1 should be delivered, got={got:?}");
    assert!(got[0].contains("fail-1"));
}
