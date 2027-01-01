use wing_photovault_core::config::{Config, ScheduleConfig, ScheduleTaskConfig, StorageConfig};
use wing_photovault_core::model::{AccessMode, BackupMode, MediaType, StorageTier};

use super::{build_scheduled_job_input, evaluate_due_schedules};
use crate::commands::jobs::QueuedJobArgs;

#[test]
fn build_scheduled_job_input_emits_valid_allowlisted_argv() {
    let cfg = Config {
        storages: vec![
            StorageConfig {
                id: "ssd_hot".into(),
                root: "/mnt/hot".into(),
                media: MediaType::Nvme,
                tier: StorageTier::Hot,
                access_mode: AccessMode::Managed,
                backup_mode: BackupMode::None,
                failure_domain: Some("pc-1".into()),
                backup_domain: None,
                sealed: false,
                min_free_gb: None,
                volume_id: None,
                priority: None,
                io_workers: None,
                io_group: None,
                exclude_paths: vec![],
                remote_scan: None,
            },
            StorageConfig {
                id: "nas_bk".into(),
                root: "/mnt/bk".into(),
                media: MediaType::Nas,
                tier: StorageTier::Backup,
                access_mode: AccessMode::Managed,
                backup_mode: BackupMode::Managed,
                failure_domain: Some("nas-1".into()),
                backup_domain: None,
                sealed: false,
                min_free_gb: None,
                volume_id: None,
                priority: None,
                io_workers: None,
                io_group: None,
                exclude_paths: vec![],
                remote_scan: None,
            },
        ],
        schedule: ScheduleConfig {
            enabled: true,
            tasks: vec![],
        },
        ..Default::default()
    };

    let task = ScheduleTaskConfig {
        id: "nightly-verify".into(),
        op: "verify".into(),
        enabled: true,
        every: "1d".into(),
        target: Some("ssd_hot:2026".into()),
        to: None,
        max_duration: Some("30m".into()),
        ac_power_only: true,
        cooldown_every: Some(100),
        cooldown_secs: Some(5),
        older_than_days: Some(30),
        full: false,
        max_consecutive_failures: 3,
    };
    let job = build_scheduled_job_input(&cfg, "/cat.db", None, &task).unwrap();
    let parsed = QueuedJobArgs::parse_and_validate(&job.args_json, "verify").unwrap();
    assert_eq!(
        parsed.argv,
        vec![
            "verify",
            "ssd_hot:2026",
            "--older-than-days=30",
            "--cooldown-every=100",
            "--cooldown-secs=5",
            "--max-duration=1800s",
            "--ac-power-only",
        ]
    );
}

#[test]
fn dry_run_evaluation_handles_missing_jobs_db_without_error() {
    let cfg = Config {
        schedule: ScheduleConfig {
            enabled: true,
            tasks: vec![ScheduleTaskConfig {
                id: "hourly-scan".into(),
                op: "scan".into(),
                enabled: true,
                every: "1h".into(),
                target: None,
                to: None,
                max_duration: None,
                ac_power_only: false,
                cooldown_every: None,
                cooldown_secs: None,
                older_than_days: None,
                full: false,
                max_consecutive_failures: 3,
            }],
        },
        ..Default::default()
    };
    let rep = evaluate_due_schedules(&cfg, None, 1_000_000_000, true).unwrap();
    assert_eq!(rep.would_enqueue, 1);
    assert_eq!(rep.enqueued, 0);
    assert_eq!(rep.tasks[0].outcome, "would_enqueue");
}
