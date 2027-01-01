use super::*;

#[test]
fn rejects_external_backup_with_managed_access_mode() {
    let cfg = Config {
        host: HostConfig::default(),
        general: GeneralConfig::default(),
        scan: ScanConfig::default(),
        hash: HashConfig::default(),
        performance: PerformanceConfig::default(),
        exif: ExifConfig::default(),
        stats: StatsConfig::default(),
        trash: TrashConfig::default(),
        jobs: JobsConfig::default(),
        schedule: ScheduleConfig::default(),
        storages: vec![StorageConfig {
            id: "nas_ext".into(),
            root: PathBuf::from(r"\\eagle\photos"),
            media: MediaType::Nas,
            tier: StorageTier::Backup,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::External,
            failure_domain: Some("nas-eagle".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            io_group: None,
            exclude_paths: vec![],
            remote_scan: None,
        }],
    };
    assert!(cfg.validate().is_err());
}

#[test]
fn enforces_read_only_and_backup_invariants() {
    let ext = StorageConfig {
        id: "nas_ext".into(),
        root: PathBuf::from(r"\\eagle\photos"),
        media: MediaType::Nas,
        tier: StorageTier::Backup,
        access_mode: AccessMode::ReadOnly,
        backup_mode: BackupMode::External,
        failure_domain: Some("nas-eagle".into()),
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    };
    assert!(!ext.allows_mutation());
    assert!(!ext.allows_duplicate_quarantine());

    let managed_backup = StorageConfig {
        id: "nas_mgr".into(),
        root: PathBuf::from(r"\\eagle\photos2"),
        media: MediaType::Nas,
        tier: StorageTier::Backup,
        access_mode: AccessMode::Managed,
        backup_mode: BackupMode::Managed,
        failure_domain: Some("nas-eagle".into()),
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    };
    assert!(managed_backup.allows_mutation());
    assert!(!managed_backup.allows_duplicate_quarantine());
}

#[test]
fn rejects_negative_gear_prices_in_stats_config() {
    let mut stats = StatsConfig::default();
    stats.lens_prices.insert("RF100-500mm".into(), -100.0);
    let cfg = Config {
        host: HostConfig::default(),
        general: GeneralConfig::default(),
        scan: ScanConfig::default(),
        hash: HashConfig::default(),
        performance: PerformanceConfig::default(),
        exif: ExifConfig::default(),
        stats,
        trash: TrashConfig::default(),
        jobs: JobsConfig::default(),
        schedule: ScheduleConfig::default(),
        storages: vec![],
    };
    assert!(cfg.validate().is_err());
}

#[test]
fn rejects_non_positive_crop_factor_in_stats_config() {
    let mut stats = StatsConfig::default();
    stats.camera_crop_factors.insert("Canon EOS R7".into(), 0.0);
    let cfg = Config {
        host: HostConfig::default(),
        general: GeneralConfig::default(),
        scan: ScanConfig::default(),
        hash: HashConfig::default(),
        performance: PerformanceConfig::default(),
        exif: ExifConfig::default(),
        stats,
        trash: TrashConfig::default(),
        jobs: JobsConfig::default(),
        schedule: ScheduleConfig::default(),
        storages: vec![],
    };
    assert!(cfg.validate().is_err());
}

#[test]
fn per_storage_io_workers_override_and_validation_works() {
    let perf = PerformanceConfig {
        nas_io_workers: 2,
        ..Default::default()
    };
    let eagle = StorageConfig {
        id: "nas_eagle".into(),
        root: PathBuf::from("/mnt/eagle"),
        media: MediaType::Nas,
        tier: StorageTier::Backup,
        access_mode: AccessMode::Managed,
        backup_mode: BackupMode::Managed,
        failure_domain: Some("nas-eagle".into()),
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: Some(6),
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    };
    let saturn = StorageConfig {
        id: "nas_saturn".into(),
        root: PathBuf::from("/mnt/saturn"),
        media: MediaType::Nas,
        tier: StorageTier::Backup,
        access_mode: AccessMode::ReadOnly,
        backup_mode: BackupMode::External,
        failure_domain: Some("nas-saturn".into()),
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: Some(1),
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    };
    let default_nas = StorageConfig {
        id: "nas_default".into(),
        root: PathBuf::from("/mnt/other"),
        media: MediaType::Nas,
        tier: StorageTier::Backup,
        access_mode: AccessMode::ReadOnly,
        backup_mode: BackupMode::External,
        failure_domain: None,
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    };
    assert_eq!(perf.workers_for_storage(&eagle), 6);
    assert_eq!(perf.workers_for_storage(&saturn), 1);
    assert_eq!(perf.workers_for_storage(&default_nas), 2);

    let mut bad = default_nas;
    bad.io_workers = Some(0);
    let cfg = Config {
        host: HostConfig::default(),
        general: GeneralConfig::default(),
        scan: ScanConfig::default(),
        hash: HashConfig::default(),
        performance: perf,
        exif: ExifConfig::default(),
        stats: StatsConfig::default(),
        trash: TrashConfig::default(),
        jobs: JobsConfig::default(),
        schedule: ScheduleConfig::default(),
        storages: vec![bad],
    };
    assert!(cfg.validate().is_err());
}

#[test]
fn rejects_overflowing_jobs_retention_days() {
    let cfg = Config {
        jobs: JobsConfig {
            retention_days: u32::MAX,
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(cfg.validate().is_err());
}

#[test]
fn validates_jobs_queue_and_concurrency_limits_and_effective_io_group() {
    let cfg_zero_conc = Config {
        jobs: JobsConfig {
            max_concurrent_jobs: 0,
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(cfg_zero_conc.validate().is_err());

    let cfg_zero_queue = Config {
        jobs: JobsConfig {
            max_queued_jobs: 0,
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(cfg_zero_queue.validate().is_err());

    let mut st = StorageConfig {
        id: "hdd_part1".into(),
        root: PathBuf::from("/mnt/hdd1"),
        media: MediaType::Hdd,
        tier: StorageTier::Archive,
        access_mode: AccessMode::Managed,
        backup_mode: BackupMode::None,
        failure_domain: None,
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    };
    assert_eq!(st.effective_io_group(), "hdd_part1");
    st.io_group = Some("   ".into());
    assert_eq!(st.effective_io_group(), "hdd_part1");
    st.io_group = Some("  hdd-disk-a ".into());
    assert_eq!(st.effective_io_group(), "hdd-disk-a");
}

#[test]
fn validates_schedule_config_fail_closed() {
    let hot = StorageConfig {
        id: "ssd_hot".into(),
        root: PathBuf::from("/mnt/hot"),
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
    };
    let bk_ro = StorageConfig {
        id: "nas_ext".into(),
        root: PathBuf::from("/mnt/ext"),
        media: MediaType::Nas,
        tier: StorageTier::Backup,
        access_mode: AccessMode::ReadOnly,
        backup_mode: BackupMode::External,
        failure_domain: Some("nas-ext".into()),
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    };
    let bk_ok = StorageConfig {
        id: "nas_bk".into(),
        root: PathBuf::from("/mnt/bk"),
        media: MediaType::Nas,
        tier: StorageTier::Backup,
        access_mode: AccessMode::Managed,
        backup_mode: BackupMode::Managed,
        failure_domain: Some("nas-bk".into()),
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    };

    let base_task = |id: &str, op: &str, every: &str| ScheduleTaskConfig {
        id: id.into(),
        op: op.into(),
        enabled: true,
        every: every.into(),
        target: None,
        to: None,
        max_duration: None,
        ac_power_only: false,
        cooldown_every: None,
        cooldown_secs: None,
        older_than_days: None,
        full: false,
        max_consecutive_failures: 3,
    };

    let valid = Config {
        storages: vec![hot.clone(), bk_ro.clone(), bk_ok.clone()],
        schedule: ScheduleConfig {
            enabled: true,
            tasks: vec![
                ScheduleTaskConfig {
                    target: Some("ssd_hot".into()),
                    max_duration: Some("30m".into()),
                    ac_power_only: true,
                    ..base_task("daily-verify", "verify", "1d")
                },
                ScheduleTaskConfig {
                    to: Some("nas_bk".into()),
                    ..base_task("nightly-backup", "backup", "12h")
                },
            ],
        },
        ..Default::default()
    };
    assert!(valid.validate().is_ok());

    // Reject duplicate ID
    let mut dup = valid.clone();
    dup.schedule.tasks[1].id = "daily-verify".into();
    assert!(dup.validate().is_err());

    // Reject invalid op
    let mut bad_op = valid.clone();
    bad_op.schedule.tasks[0].op = "trash".into();
    assert!(bad_op.validate().is_err());

    // Reject external read-only backup destination
    let mut bad_to = valid.clone();
    bad_to.schedule.tasks[1].to = Some("nas_ext".into());
    assert!(bad_to.validate().is_err());

    // Reject max_duration on backup
    let mut bad_dur = valid.clone();
    bad_dur.schedule.tasks[1].max_duration = Some("10m".into());
    assert!(bad_dur.validate().is_err());

    // Reject invalid id starting with '-'
    let mut bad_id = valid.clone();
    bad_id.schedule.tasks[0].id = "-bad".into();
    assert!(bad_id.validate().is_err());

    // Reject zero max_consecutive_failures
    let mut zero_fail = valid.clone();
    zero_fail.schedule.tasks[0].max_consecutive_failures = 0;
    assert!(zero_fail.validate().is_err());

    // Reject backup without explicit `to`
    let mut no_to = valid.clone();
    no_to.schedule.tasks[1].to = None;
    assert!(no_to.validate().is_err());

    // Reject backup targeting non-backup tier storage
    let mut hot_to = valid.clone();
    hot_to.schedule.tasks[1].to = Some("ssd_hot".into());
    assert!(hot_to.validate().is_err());

    // Reject scan target with path prefix
    let mut scan_prefix = valid.clone();
    scan_prefix.schedule.tasks.push(ScheduleTaskConfig {
        target: Some("ssd_hot:2026".into()),
        ..base_task("bad-scan", "scan", "1h")
    });
    assert!(scan_prefix.validate().is_err());

    // Accept verify target with safe prefix, reject traversal prefix
    let mut verify_prefix = valid.clone();
    verify_prefix.schedule.tasks[0].target = Some("ssd_hot:2026/01".into());
    assert!(verify_prefix.validate().is_ok());
    verify_prefix.schedule.tasks[0].target = Some("ssd_hot:../escape".into());
    assert!(verify_prefix.validate().is_err());

    // Reject out-of-range older_than_days
    let mut bad_days = valid;
    bad_days.schedule.tasks[0].older_than_days = Some(1_000_000_000);
    assert!(bad_days.validate().is_err());
}
