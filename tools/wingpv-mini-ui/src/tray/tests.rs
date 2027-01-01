use std::collections::HashMap;

use super::*;

fn sample_job(id: &str, state: &str) -> DaemonJobSummary {
    DaemonJobSummary {
        job_id: id.to_string(),
        op_type: "backup".to_string(),
        state: state.to_string(),
        pause_reason: None,
        priority: "normal".to_string(),
        phase: None,
        progress_done: 0,
        progress_total: None,
        progress_unit: None,
        bytes_done: 0,
        bytes_total: None,
        rate_bps: None,
        eta_secs: None,
        message: None,
        error_code: None,
        created_at: 1,
        updated_at: 1,
        started_at: None,
        finished_at: None,
        resumable: true,
    }
}

#[test]
fn compute_tray_status_maps_sources_errors_and_job_buckets() {
    let disc = compute_tray_status(
        &MonitorSource::Disconnected,
        &[sample_job("j1", "running")],
        None,
    );
    assert_eq!(disc.badge, TrayBadgeState::Disconnected);
    assert!(disc.tooltip.contains("未接続"));

    let ipc_idle = compute_tray_status(
        &MonitorSource::DaemonIpc {
            endpoint: "pipe".to_string(),
        },
        &[sample_job("j1", "completed")],
        None,
    );
    assert_eq!(ipc_idle.badge, TrayBadgeState::Idle);
    assert!(ipc_idle.tooltip.contains("常駐接続"));

    let cli_idle = compute_tray_status(&MonitorSource::CliPolling, &[], None);
    assert_eq!(cli_idle.badge, TrayBadgeState::Idle);
    assert!(cli_idle.tooltip.contains("CLI 監視"));

    // Monitor error on CliPolling must report Attention (never Idle), even with empty/completed jobs.
    let cli_err = compute_tray_status(
        &MonitorSource::CliPolling,
        &[],
        Some("wingpv jobs exited with error"),
    );
    assert_eq!(cli_err.badge, TrayBadgeState::Attention);
    assert!(cli_err.tooltip.contains("監視エラー"));
    assert!(cli_err.tooltip.contains("wingpv jobs"));

    // Once error clears, status recovers to Idle.
    let recovered = compute_tray_status(&MonitorSource::CliPolling, &[], None);
    assert_eq!(recovered.badge, TrayBadgeState::Idle);

    let running = compute_tray_status(
        &MonitorSource::CliPolling,
        &[sample_job("j1", "running"), sample_job("j2", "queued")],
        None,
    );
    assert_eq!(running.badge, TrayBadgeState::Running);
    assert!(running.tooltip.contains("実行中: 1"));
    assert!(running.tooltip.contains("待機中: 1"));

    let attention = compute_tray_status(
        &MonitorSource::CliPolling,
        &[sample_job("j1", "running"), sample_job("j2", "failed")],
        None,
    );
    assert_eq!(attention.badge, TrayBadgeState::Attention);
    assert!(attention.tooltip.contains("要確認: 1"));
}

#[test]
fn render_tray_icon_rgba_produces_distinct_valid_icons() {
    let states = [
        TrayBadgeState::Disconnected,
        TrayBadgeState::Idle,
        TrayBadgeState::Running,
        TrayBadgeState::Attention,
    ];
    let mut rendered = Vec::new();
    for st in states {
        let (rgba, w, h) = render_tray_icon_rgba(st);
        assert_eq!(w, ICON_SIZE);
        assert_eq!(h, ICON_SIZE);
        assert_eq!(rgba.len(), (ICON_SIZE * ICON_SIZE * 4) as usize);
        rendered.push(rgba);
    }
    for i in 0..rendered.len() {
        for j in (i + 1)..rendered.len() {
            assert_ne!(rendered[i], rendered[j], "badge icons {i} and {j} must differ");
        }
    }
}

fn env_fn<'a>(map: &'a HashMap<&'a str, &'a str>) -> impl Fn(&str) -> Option<String> + 'a {
    move |k: &str| map.get(k).map(|v| (*v).to_string())
}

#[test]
fn should_skip_tray_respects_test_ci_and_opt_out_env() {
    let empty: HashMap<&str, &str> = HashMap::new();

    assert!(!should_skip_tray_with(env_fn(&empty), false, false));
    assert!(should_skip_tray_with(env_fn(&empty), true, false));
    assert!(should_skip_tray_with(env_fn(&empty), false, true));

    let opt_out = HashMap::from([("WINGPV_NO_TRAY", "1")]);
    assert!(should_skip_tray_with(env_fn(&opt_out), false, false));

    let ci = HashMap::from([("CI", "true")]);
    assert!(should_skip_tray_with(env_fn(&ci), false, false));
}

#[test]
fn close_to_tray_command_uses_minimize_on_windows_and_hide_elsewhere() {
    assert_eq!(
        close_to_tray_command_for(true),
        egui::ViewportCommand::Minimized(true)
    );
    assert_eq!(
        close_to_tray_command_for(false),
        egui::ViewportCommand::Visible(false)
    );
}
