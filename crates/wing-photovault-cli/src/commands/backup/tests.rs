use std::path::PathBuf;

use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::model::{AccessMode, BackupMode, MediaType, StorageTier};

use crate::common::resolve_cli_date_range;

use super::group_online_backup_shards;
use super::sync::resolve_sync_workers;

fn make_backup_storage(
    id: &str,
    media: MediaType,
    domain: Option<&str>,
    priority: Option<i32>,
    io_workers: Option<usize>,
) -> StorageConfig {
    StorageConfig {
        id: id.into(),
        root: PathBuf::from(format!("/mnt/{id}")),
        media,
        tier: StorageTier::Backup,
        access_mode: AccessMode::Managed,
        backup_mode: BackupMode::Managed,
        failure_domain: domain.map(str::to_string),
        backup_domain: domain.map(str::to_string),
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority,
        io_workers,
        io_group: None,
        exclude_paths: vec![],
    }
}

#[test]
fn group_online_backup_shards_preserves_domain_order_and_sorts_by_priority_desc() {
    let nas_a_low = make_backup_storage("nas_a_2", MediaType::Nas, Some("nas_a"), Some(10), None);
    let usb_b = make_backup_storage("usb_b_1", MediaType::Hdd, Some("usb_b"), Some(50), None);
    let nas_a_high = make_backup_storage("nas_a_1", MediaType::Nas, Some("nas_a"), Some(90), None);

    let (domains, by_domain) =
        group_online_backup_shards(vec![&nas_a_low, &usb_b, &nas_a_high]);

    assert_eq!(domains, vec!["nas_a".to_string(), "usb_b".to_string()]);
    let nas_ids: Vec<&str> = by_domain["nas_a"].iter().map(|s| s.id.as_str()).collect();
    assert_eq!(nas_ids, vec!["nas_a_1", "nas_a_2"]);
    let usb_ids: Vec<&str> = by_domain["usb_b"].iter().map(|s| s.id.as_str()).collect();
    assert_eq!(usb_ids, vec!["usb_b_1"]);
}

#[test]
fn resolve_sync_workers_respects_dry_run_cooldown_and_media_parallelism() {
    let cfg = Config {
        host: Default::default(),
        general: Default::default(),
        scan: Default::default(),
        hash: Default::default(),
        performance: Default::default(),
        exif: Default::default(),
        stats: Default::default(),
        trash: Default::default(),
        jobs: Default::default(),
        storages: vec![],
    };
    let nvme = make_backup_storage("nvme_bk", MediaType::Nvme, Some("nvme"), Some(100), None);
    let hdd = make_backup_storage("hdd_bk", MediaType::Hdd, Some("hdd"), Some(100), None);
    let custom = make_backup_storage("custom_bk", MediaType::Hdd, Some("hdd"), Some(100), Some(3));

    assert_eq!(resolve_sync_workers(&cfg, &nvme, true, 0, 0), 1);
    assert_eq!(resolve_sync_workers(&cfg, &nvme, false, 10, 5), 1);
    assert_eq!(
        resolve_sync_workers(&cfg, &nvme, false, 0, 0),
        cfg.performance.workers_for_storage(&nvme).max(1)
    );
    assert_eq!(
        resolve_sync_workers(&cfg, &hdd, false, 0, 0),
        cfg.performance.workers_for_storage(&hdd).max(1)
    );
    assert_eq!(resolve_sync_workers(&cfg, &custom, false, 0, 0), 3);
}

#[test]
fn resolve_cli_date_range_normalizes_and_rejects_inverted_bounds() {
    let (from, to) = resolve_cli_date_range(Some("2026-03"), None, None).unwrap();
    assert_eq!(from.as_deref(), Some("2026-03-01T00:00:00"));
    assert_eq!(to.as_deref(), Some("2026-03-31T23:59:59"));

    let err = resolve_cli_date_range(None, Some("2026-05-01"), Some("2026-04-01")).unwrap_err();
    assert!(err.to_string().contains("invalid date range"));
}
