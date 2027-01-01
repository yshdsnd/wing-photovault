use super::*;
use crate::config::{
    ExifConfig, GeneralConfig, HashConfig, HostConfig, PerformanceConfig, ScanConfig,
    StatsConfig,
};

fn mk_storage(id: &str, root: &str, purpose: StoragePurpose, media: MediaType) -> StorageConfig {
    let (tier, access_mode, backup_mode) = purpose.to_technical();
    StorageConfig {
        id: id.into(),
        root: PathBuf::from(root),
        media,
        tier,
        access_mode,
        backup_mode,
        failure_domain: Some(format!("dom-{id}")),
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    }
}

#[test]
fn preserves_comments_and_other_sections_during_diff_edit() {
    let existing = r#"# 日本語ヘッダコメント
[host]
id = "ikaros"
name = "Ikaros PC"

[general]
db_path = "./wing-photovault.db"

[exif.lens_aliases]
# レンズ正規化コメント
"Unknown 100-400mm" = "EF100-400mm f/4.5-5.6L IS USM"

# ホットSSDコメント
[[storages]]
id = "ssd_hot_j"
root = 'J:\Users\yshd\Pictures'
media = "nvme"
tier = "hot"
access_mode = "managed"
backup_mode = "none"
failure_domain = "ikaros-nvme-j"

[[storages]]
id = "old_hdd"
root = 'F:\Old'
media = "hdd"
tier = "archive"
access_mode = "managed"
backup_mode = "none"
"#;
    let mut cfg: Config = toml::from_str(existing).unwrap();
    // Remove old_hdd, add nas_backup_eagle
    cfg.storages.retain(|s| s.id != "old_hdd");
    let mut eagle = mk_storage(
        "nas_backup_eagle",
        r"\\eagle.local\yoshi\Pictures",
        StoragePurpose::ManagedBackup,
        MediaType::Nas,
    );
    eagle.io_workers = Some(4);
    cfg.storages.push(eagle);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wing-photovault.toml");
    fs::write(&path, existing).unwrap();

    let bak = save_config_safely(&path, Some(existing), &cfg)
        .unwrap()
        .expect("should create .bak");
    assert!(bak.exists());

    let saved_text = fs::read_to_string(&path).unwrap();
    assert!(saved_text.contains("# 日本語ヘッダコメント"));
    assert!(saved_text.contains("# レンズ正規化コメント"));
    assert!(saved_text.contains("Unknown 100-400mm"));

    let reloaded = Config::load(&path).unwrap();
    assert_eq!(reloaded.storages.len(), 2);
    assert_eq!(reloaded.storages[0].id, "ssd_hot_j");
    assert_eq!(reloaded.storages[1].id, "nas_backup_eagle");
    assert_eq!(reloaded.storages[1].io_workers, Some(4));
}

#[test]
fn creates_brand_new_config_and_rejects_invalid_external_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("new-config.toml");

    let cfg = Config {
        host: HostConfig {
            id: "my-pc".into(),
            name: "My PC".into(),
        },
        general: GeneralConfig::default(),
        scan: ScanConfig::default(),
        hash: HashConfig::default(),
        performance: PerformanceConfig::default(),
        exif: ExifConfig::default(),
        stats: StatsConfig::default(),
        trash: crate::config::TrashConfig::default(),
        jobs: crate::config::JobsConfig::default(),
        schedule: crate::config::ScheduleConfig::default(),
        storages: vec![mk_storage(
            "nas_saturn",
            r"\\saturn.local\Public\Photo",
            StoragePurpose::ExternalBackup,
            MediaType::Nas,
        )],
    };
    let bak = save_config_safely(&path, None, &cfg).unwrap();
    assert!(bak.is_none());

    let loaded = Config::load(&path).unwrap();
    assert_eq!(loaded.storages.len(), 1);
    assert_eq!(loaded.storages[0].access_mode, AccessMode::ReadOnly);
    assert_eq!(loaded.storages[0].backup_mode, BackupMode::External);

    // Attempt invalid edit (external + managed) must fail closed without clobbering file
    let mut bad = loaded.clone();
    bad.storages[0].access_mode = AccessMode::Managed;
    assert!(save_config_safely(&path, None, &bad).is_err());
    let still_good = Config::load(&path).unwrap();
    assert_eq!(still_good.storages[0].access_mode, AccessMode::ReadOnly);
}
