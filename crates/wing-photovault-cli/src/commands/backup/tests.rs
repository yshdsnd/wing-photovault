use std::path::PathBuf;

use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::model::{AccessMode, BackupMode, MediaType, StorageTier};

use crate::common::resolve_cli_date_range;

use super::group_online_backup_shards;
use super::sync::{resolve_sync_workers, BackupDispatchGate};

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
        remote_scan: None,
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
        schedule: Default::default(),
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

#[test]
fn cmd_sync_backup_stops_mid_run_on_battery_and_commits_in_flight_copy() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tempfile::tempdir;
    use wing_photovault_core::platform::PowerSourceState;
    use wing_photovault_db::{JobFilter, JobState, JobsDatabase};

    use crate::cli::OutputFormat;
    use crate::commands::scan::{cmd_scan, ScanOpts};
    use super::sync::{cmd_sync_backup_with_power_check, SyncBackupOpts};

    let tmp = tempdir().unwrap();
    let db_path = tmp.path().join("vault.db");
    let src_dir = tmp.path().join("ssd_hot");
    let dst_dir = tmp.path().join("nas_backup");
    std::fs::create_dir_all(src_dir.join("2026")).unwrap();
    std::fs::create_dir_all(&dst_dir).unwrap();
    for i in 1..=5 {
        std::fs::write(
            src_dir.join(format!("2026/IMG_{i:04}.JPG")),
            format!("backup-power-photo-{i}").as_bytes(),
        )
        .unwrap();
    }

    let cfg_path = tmp.path().join("wing-photovault.toml");
    let cfg_toml = format!(
        r#"
[host]
id = "unit-test-host"
name = "Unit Test Host"

[general]
db_path = '{}'

[exif]
backend = "native"

[performance]
nvme_workers = 1
hdd_workers = 1
nas_workers = 1

[[storages]]
id = "ssd_hot"
root = '{}'
media = "hdd"
tier = "hot"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc-1"

[[storages]]
id = "nas_backup"
root = '{}'
media = "hdd"
tier = "backup"
access_mode = "managed"
backup_mode = "managed"
failure_domain = "nas-1"
"#,
        db_path.display().to_string().replace('\\', "/"),
        src_dir.display().to_string().replace('\\', "/"),
        dst_dir.display().to_string().replace('\\', "/"),
    );
    std::fs::write(&cfg_path, cfg_toml).unwrap();
    drop(wing_photovault_db::Database::create_new(&db_path).unwrap());

    cmd_scan(
        &cfg_path,
        ScanOpts {
            storage_filter: Some("ssd_hot"),
            full: false,
            export_jsonl: false,
            cooldown_every: 0,
            cooldown_secs: 0,
            max_files: None,
            max_duration: None,
            ac_power_only: false,
            quiet: true,
            format: OutputFormat::Json,
        },
    )
    .unwrap();

    // Calls 0 (pre-flight) and 1 (post-plan) return AcOnline; call 2+ (after first copy) returns OnBattery.
    let checks = AtomicUsize::new(0);
    let err = cmd_sync_backup_with_power_check(
        &cfg_path,
        SyncBackupOpts {
            dst_storage_id: "nas_backup",
            from_storage_id: Some("ssd_hot"),
            from_path_prefix: None,
            path_contains: None,
            path_regex: None,
            include_sidecars: true,
            skip_exported: false,
            limit: None,
            cooldown_every: 0,
            cooldown_secs: 0,
            ac_power_only: true,
            dry_run: false,
            quiet: true,
            emit_output: false,
        },
        OutputFormat::Json,
        || {
            if checks.fetch_add(1, Ordering::SeqCst) < 2 {
                PowerSourceState::AcOnline
            } else {
                PowerSourceState::OnBattery
            }
        },
        Duration::ZERO,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("battery"),
        "expected battery power error, got: {err}"
    );

    // At least 1 in-flight file was committed cleanly, and not all 5 were copied.
    let copied_on_disk = std::fs::read_dir(dst_dir.join("2026"))
        .unwrap()
        .filter_map(Result::ok)
        .count();
    assert!(
        (1..5).contains(&copied_on_disk),
        "expected partial backup committed before stopping, got {copied_on_disk} files"
    );

    let conn = rusqlite::Connection::open_with_flags(
        &db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let (status,): (String,) = conn
        .query_row(
            "SELECT status FROM scan_runs WHERE mode = 'sync-backup' ORDER BY id DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?,)),
        )
        .unwrap();
    assert_eq!(status, "paused_power");

    let db = wing_photovault_db::Database::open_read_only(&db_path).unwrap();
    let committed_journals = db
        .list_journal_entries(&wing_photovault_db::JournalFilter {
            op_type: Some(wing_photovault_db::JournalOpType::Backup.as_str().to_string()),
            state: Some(wing_photovault_db::JournalState::Committed.as_str().to_string()),
            ..Default::default()
        })
        .unwrap()
        .len();
    assert_eq!(committed_journals, copied_on_disk);

    let jobs_path = JobsDatabase::default_path_for_catalog(&db_path);
    let jobs_db = JobsDatabase::open_or_create(&jobs_path).unwrap();
    let jobs = jobs_db.list_jobs(&JobFilter::default()).unwrap();
    let backup_job = jobs
        .iter()
        .find(|j| j.op_type == "backup")
        .expect("backup job recorded");
    assert_eq!(backup_job.state, JobState::Blocked);
    assert_eq!(backup_job.error_code.as_deref(), Some("ON_BATTERY"));
}

#[test]
fn backup_dispatch_gate_gates_permits_and_wakes_waiters_on_stop() {
    use std::sync::{mpsc, Arc, Barrier};

    let workers = 3;
    for _ in 0..200 {
        let gate = Arc::new(BackupDispatchGate::new(1));
        assert!(gate.acquire_permit(), "initial permit must be granted");

        let barrier = Arc::new(Barrier::new(workers + 1));
        let (done_tx, done_rx) = mpsc::channel();
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                let g = Arc::clone(&gate);
                let b = Arc::clone(&barrier);
                let tx = done_tx.clone();
                std::thread::spawn(move || {
                    b.wait();
                    let _ = tx.send(g.acquire_permit());
                })
            })
            .collect();
        drop(done_tx);

        barrier.wait();
        gate.stop();

        for i in 0..workers {
            let res = done_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap_or_else(|err| panic!("worker {i} hung on BackupDispatchGate::stop: {err}"));
            assert!(!res, "stopped gate must return false");
        }
        for h in handles {
            h.join().expect("join waiter");
        }
    }
}

#[test]
fn backup_cooldown_blocks_next_copy_and_interrupts_on_power_loss() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};
    use wing_photovault_core::platform::PowerSourceState;
    use crate::cli::OutputFormat;
    use crate::commands::backup::sync::{cmd_sync_backup_with_power_check, SyncBackupOpts};
    use crate::commands::scan::{cmd_scan, ScanOpts};

    let tmp = tempfile::tempdir().unwrap();
    let src_dir = tmp.path().join("ssd_hot");
    let dst_dir = tmp.path().join("nas_backup");
    std::fs::create_dir_all(src_dir.join("2026")).unwrap();
    std::fs::create_dir_all(&dst_dir).unwrap();
    for i in 1..=3 {
        std::fs::write(
            src_dir.join(format!("2026/IMG_{i:04}.JPG")),
            format!("cooldown-backup-photo-{i}"),
        )
        .unwrap();
    }
    let db_path = tmp.path().join("catalog.db");
    let cfg_path = tmp.path().join("wing-photovault.toml");
    let cfg_toml = format!(
        r#"
[host]
id = "backup-cooldown-host"
name = "Backup Cooldown Host"

[general]
db_path = '{}'

[exif]
backend = "native"

[[storages]]
id = "ssd_hot"
root = '{}'
media = "nvme"
tier = "hot"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc-nvme-1"

[[storages]]
id = "nas_backup"
root = '{}'
media = "nas"
tier = "backup"
access_mode = "managed"
backup_mode = "managed"
failure_domain = "nas-managed-1"
"#,
        db_path.display(),
        src_dir.display(),
        dst_dir.display()
    );
    std::fs::write(&cfg_path, cfg_toml).unwrap();
    drop(wing_photovault_db::Database::create_new(&db_path).unwrap());

    cmd_scan(
        &cfg_path,
        ScanOpts {
            storage_filter: Some("ssd_hot"),
            full: false,
            export_jsonl: false,
            cooldown_every: 0,
            cooldown_secs: 0,
            max_files: None,
            max_duration: None,
            ac_power_only: false,
            quiet: true,
            format: OutputFormat::Json,
        },
    )
    .unwrap();

    // Calls 0 (pre-flight) and 1 (post-plan) return AcOnline; call 2+ (during cooldown after file 1) returns OnBattery.
    let checks = AtomicUsize::new(0);
    let started = Instant::now();
    let err = cmd_sync_backup_with_power_check(
        &cfg_path,
        SyncBackupOpts {
            dst_storage_id: "nas_backup",
            from_storage_id: Some("ssd_hot"),
            from_path_prefix: None,
            path_contains: None,
            path_regex: None,
            include_sidecars: true,
            skip_exported: false,
            limit: None,
            cooldown_every: 1,
            cooldown_secs: 10,
            ac_power_only: true,
            dry_run: false,
            quiet: true,
            emit_output: false,
        },
        OutputFormat::Json,
        || {
            if checks.fetch_add(1, Ordering::SeqCst) < 2 {
                PowerSourceState::AcOnline
            } else {
                PowerSourceState::OnBattery
            }
        },
        Duration::ZERO,
    )
    .unwrap_err();
    let elapsed = started.elapsed();
    assert!(
        err.to_string().contains("battery"),
        "expected battery power error, got: {err}"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "10s cooldown must interrupt promptly on power loss (elapsed={elapsed:?})"
    );

    let copied_on_disk = std::fs::read_dir(dst_dir.join("2026"))
        .unwrap()
        .filter_map(Result::ok)
        .count();
    assert_eq!(
        copied_on_disk, 1,
        "worker must not start file 2 while receiver is paused in cooldown"
    );
}

#[test]
fn backup_flush_error_unblocks_workers_when_channel_is_full() {
    use std::sync::mpsc;
    use std::time::Duration;
    use wing_photovault_core::platform::PowerSourceState;
    use crate::cli::OutputFormat;
    use crate::commands::backup::sync::{cmd_sync_backup_with_hooks, SyncBackupOpts};
    use crate::commands::scan::{cmd_scan, ScanOpts};

    for (label, cooldown_every, cooldown_secs) in [
        ("cooldown-enabled", 130usize, 2u64),
        ("cooldown-disabled", 0usize, 0u64),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = tmp.path().join("ssd_hot");
        let dst_dir = tmp.path().join("nas_backup");
        std::fs::create_dir_all(src_dir.join("2026")).unwrap();
        std::fs::create_dir_all(&dst_dir).unwrap();
        for i in 1..=130 {
            std::fs::write(
                src_dir.join(format!("2026/IMG_{i:04}.JPG")),
                format!("flush-err-photo-{i}"),
            )
            .unwrap();
        }
        let db_path = tmp.path().join("catalog.db");
        let cfg_path = tmp.path().join("wing-photovault.toml");
        let cfg_toml = format!(
            r#"
[host]
id = "backup-flush-err-host"
name = "Backup Flush Err Host"

[general]
db_path = '{}'

[exif]
backend = "native"

[performance]
db_batch_size = 50

[[storages]]
id = "ssd_hot"
root = '{}'
media = "nvme"
tier = "hot"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc-nvme-1"

[[storages]]
id = "nas_backup"
root = '{}'
media = "nas"
tier = "backup"
access_mode = "managed"
backup_mode = "managed"
failure_domain = "nas-managed-1"
"#,
            db_path.display(),
            src_dir.display(),
            dst_dir.display()
        );
        std::fs::write(&cfg_path, cfg_toml).unwrap();
        drop(wing_photovault_db::Database::create_new(&db_path).unwrap());

        cmd_scan(
            &cfg_path,
            ScanOpts {
                storage_filter: Some("ssd_hot"),
                full: false,
                export_jsonl: false,
                cooldown_every: 0,
                cooldown_secs: 0,
                max_files: None,
                max_duration: None,
                ac_power_only: false,
                quiet: true,
                format: OutputFormat::Json,
            },
        )
        .unwrap();

        let (done_tx, done_rx) = mpsc::channel();
        let cfg_path_thread = cfg_path.clone();
        std::thread::spawn(move || {
            let res = cmd_sync_backup_with_hooks(
                &cfg_path_thread,
                SyncBackupOpts {
                    dst_storage_id: "nas_backup",
                    from_storage_id: Some("ssd_hot"),
                    from_path_prefix: None,
                    path_contains: None,
                    path_regex: None,
                    include_sidecars: true,
                    skip_exported: false,
                    limit: None,
                    cooldown_every,
                    cooldown_secs,
                    ac_power_only: false,
                    dry_run: false,
                    quiet: true,
                    emit_output: false,
                },
                OutputFormat::Json,
                || PowerSourceState::AcOnline,
                Duration::ZERO,
                || {
                    // Let workers fill the bounded sync_channel and block on send before failing.
                    std::thread::sleep(Duration::from_millis(500));
                    anyhow::bail!("injected flush_batches failure")
                },
            );
            let _ = done_tx.send(res.map_err(|e| format!("{e:#}")));
        });

        let outcome = done_rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|err| {
                panic!("[{label}] backup deadlocked on flush_batches failure: {err}")
            });
        let err_msg = outcome.expect_err(&format!("[{label}] expected flush_batches error"));
        assert!(
            err_msg.contains("injected flush_batches failure"),
            "[{label}] unexpected error: {err_msg}"
        );
    }
}
