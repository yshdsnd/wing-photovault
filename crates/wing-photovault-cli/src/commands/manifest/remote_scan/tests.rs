use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;
use wing_photovault_core::config::{
    Config, RemoteScanBinaryKind, RemoteScanConfig, StorageConfig,
};
use wing_photovault_core::model::{AccessMode, BackupMode, MediaType, StorageTier};
use wing_photovault_db::{Database, JobFilter, JobState, JobsDatabase};

use super::*;

fn setup_remote_env(storage_id: &str) -> (TempDir, Config, StorageConfig, JobSession, Database) {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("catalog.db");
    let st_root = tmp.path().join(storage_id);
    std::fs::create_dir_all(&st_root).unwrap();
    drop(Database::create_new(&db_path).unwrap());

    let storage = StorageConfig {
        id: storage_id.to_string(),
        root: st_root,
        media: MediaType::Nas,
        tier: StorageTier::Backup,
        access_mode: AccessMode::ReadOnly,
        backup_mode: BackupMode::External,
        failure_domain: Some("nas-1".into()),
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: Some(RemoteScanConfig {
            ssh_host: "nas.local".into(),
            ssh_port: None,
            ssh_user: Some("wingscan".into()),
            identity_file: None,
            known_hosts_file: None,
            binary_kind: RemoteScanBinaryKind::WingpvAgent,
            remote_bin: "/opt/wing/bin/wingpv-agent".into(),
            remote_root: "/volume1/Photos".into(),
            remote_state_cache: None,
            changed_since: None,
            native_exif: true,
            cooldown_every: 0,
            cooldown_secs: 0,
            connect_timeout_secs: None,
        }),
    };
    let mut cfg = Config::default();
    cfg.general.db_path = db_path;
    cfg.host.id = "remote-scan-test-host".into();
    cfg.storages = vec![storage.clone()];

    let (session, db) = JobSession::start(
        &cfg,
        JobSessionSpec {
            op_type: "remote-scan".to_string(),
            op_group_id: Some("remote-scan-test".to_string()),
            args_json: "{}".to_string(),
            priority: JobPriority::Low,
            resume_policy: ResumePolicy::Auto,
            catalog_lock: LockMode::Shared,
            initial_storage_locks: vec![(storage.id.clone(), LockMode::Exclusive)],
            declared_resources: JobSessionSpec::declare_resources(
                LockMode::Shared,
                vec![(storage.id.clone(), LockMode::Exclusive)],
            ),
            progress_unit: "files".to_string(),
        },
    )
    .unwrap();
    (tmp, cfg, storage, session, db)
}

fn find_wingpv_agent_bin() -> Option<PathBuf> {
    let cur = std::env::current_exe().ok()?;
    // Test binary lives in target/debug/deps/wingpv-*.exe; wingpv-agent lives in target/debug/
    let target_profile_dir = cur.parent()?.parent()?;
    let name = if cfg!(windows) {
        "wingpv-agent.exe"
    } else {
        "wingpv-agent"
    };
    let candidate = target_profile_dir.join(name);
    candidate.exists().then_some(candidate)
}

#[test]
fn read_bounded_line_rejects_oversized_line_without_oom() {
    let mut data = vec![b'a'; 128];
    data.push(b'\n');
    data.extend_from_slice(b"ok\n");
    let mut reader = BufReader::new(data.as_slice());

    assert!(matches!(
        read_bounded_line(&mut reader, 32).unwrap(),
        BoundedLine::TooLong
    ));
    match read_bounded_line(&mut reader, 32).unwrap() {
        BoundedLine::Line(s) => assert_eq!(s, "ok\n"),
        other => panic!("expected following line after drain, got {}", match other {
            BoundedLine::Eof => "Eof",
            BoundedLine::TooLong => "TooLong",
            BoundedLine::Line(_) => "Line",
        }),
    }
    assert!(matches!(
        read_bounded_line(&mut reader, 32).unwrap(),
        BoundedLine::Eof
    ));
}

#[test]
fn remote_scan_streams_real_wingpv_agent_and_imports_catalog() {
    let Some(agent_bin) = find_wingpv_agent_bin() else {
        eprintln!("skipping: wingpv-agent binary not built yet (run `cargo build --workspace`)");
        return;
    };

    let (tmp, cfg, storage, session, db) = setup_remote_env("nas_saturn");
    let job_id = session.job_id().to_string();
    let remote_src = tmp.path().join("remote_photos");
    std::fs::create_dir_all(remote_src.join("2026")).unwrap();
    std::fs::write(remote_src.join("2026/IMG_0001.JPG"), b"photo-one").unwrap();
    std::fs::write(remote_src.join("2026/IMG_0002.JPG"), b"photo-two").unwrap();

    let mut cmd = Command::new(agent_bin);
    cmd.args([
        "--storage",
        "nas_saturn",
        "--progress-format",
        "jsonl",
        "--job-id",
        &job_id,
        "--progress-every",
        "1",
        "--",
    ])
    .arg(&remote_src);

    run_remote_scan_with_command(&cfg, &storage, session, db, cmd, true, OutputFormat::Json)
        .expect("remote scan with real wingpv-agent must succeed");

    let jobs_path = JobsDatabase::default_path_for_catalog(&cfg.general.db_path);
    let jobs_db = JobsDatabase::open_existing(&jobs_path).unwrap();
    let job = jobs_db.get_job(&job_id).unwrap().unwrap();
    assert_eq!(job.state, JobState::Completed);
    assert_eq!(job.progress_done, 2);

    let db_ro = Database::open_read_only(&cfg.general.db_path).unwrap();
    let stats = db_ro
        .stats_filtered_uncached(&wing_photovault_db::StatsFilter::default())
        .unwrap();
    assert_eq!(stats.total_present_files, 2);
}

#[test]
fn remote_scan_exit_255_blocks_job_with_ssh_connection_failed() {
    let (_tmp, cfg, storage, session, db) = setup_remote_env("nas_offline");
    let job_id = session.job_id().to_string();

    let cmd = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.args(["/C", "echo Host key verification failed 1>&2 & exit /b 255"]);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", "echo 'Host key verification failed' >&2; exit 255"]);
        c
    };

    let err = run_remote_scan_with_command(&cfg, &storage, session, db, cmd, true, OutputFormat::Json)
        .unwrap_err();
    assert!(err.to_string().contains("255"), "err={err}");

    let jobs_path = JobsDatabase::default_path_for_catalog(&cfg.general.db_path);
    let jobs_db = JobsDatabase::open_existing(&jobs_path).unwrap();
    let jobs = jobs_db.list_jobs(&JobFilter::default()).unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].job_id, job_id);
    assert_eq!(jobs[0].state, JobState::Blocked);
    assert_eq!(jobs[0].error_code.as_deref(), Some("SSH_CONNECTION_FAILED"));
    assert!(
        jobs[0]
            .message
            .as_deref()
            .unwrap_or("")
            .contains("Host key verification failed"),
        "job={:?}",
        jobs[0]
    );
}

#[test]
fn remote_scan_rejects_mismatched_storage_id_fail_closed() {
    let (_tmp, cfg, storage, session, db) = setup_remote_env("nas_expected");
    let job_id = session.job_id().to_string();
    let forged = serde_json::json!({
        "storage_id": "nas_other",
        "rel_path": "2026/evil.jpg",
        "file_name": "evil.jpg",
        "file_stem": "evil",
        "ext": "jpg",
        "byte_size": 5,
        "mtime_ns": 1700000000000000000i64,
        "ctime_ns": 1700000000000000000i64,
        "media_kind": "image",
        "format": "jpeg",
        "hash_algo": "blake3",
        "hash_hex": "0000000000000000000000000000000000000000000000000000000000000000"
    })
    .to_string();

    let tmp_dir = tempfile::tempdir().unwrap();
    let payload_file = tmp_dir.path().join("forged.jsonl");
    std::fs::write(&payload_file, format!("{forged}\n")).unwrap();

    let cmd = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.args(["/C", "type"]).arg(&payload_file);
        c
    } else {
        let mut c = Command::new("cat");
        c.arg(&payload_file);
        c
    };

    let err = run_remote_scan_with_command(&cfg, &storage, session, db, cmd, true, OutputFormat::Json)
        .unwrap_err();
    assert!(err.to_string().contains("rejected 1"), "err={err}");

    let jobs_path = JobsDatabase::default_path_for_catalog(&cfg.general.db_path);
    let jobs_db = JobsDatabase::open_existing(&jobs_path).unwrap();
    let job = jobs_db.get_job(&job_id).unwrap().unwrap();
    assert_eq!(job.state, JobState::Failed);
    assert_eq!(job.error_code.as_deref(), Some("MANIFEST_REJECTED"));

    let _ = Path::new("");
}
