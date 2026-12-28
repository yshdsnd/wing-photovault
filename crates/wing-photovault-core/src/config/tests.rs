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
    };
    assert_eq!(st.effective_io_group(), "hdd_part1");
    st.io_group = Some("   ".into());
    assert_eq!(st.effective_io_group(), "hdd_part1");
    st.io_group = Some("  hdd-disk-a ".into());
    assert_eq!(st.effective_io_group(), "hdd-disk-a");
}
